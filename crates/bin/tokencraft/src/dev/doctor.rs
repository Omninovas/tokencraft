use std::{
    env, fs,
    io::ErrorKind,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use tokio::{process::Command, time::timeout};

use super::{HOST, Options, packaged, source_workspace};
use crate::postgres::{executable, postgres_tools};

pub(super) async fn check(options: &Options) -> Result<()> {
    let state = std::path::absolute(&options.state_dir)?;
    let profile = match (options.fixture, &options.profile) {
        (true, _) => "synthetic fixture",
        (_, Some(_)) => "reviewed catalog",
        _ => "bundled connector",
    };
    println!(
        "TokenCraft {} ({})",
        env!("CARGO_PKG_VERSION"),
        option_env!("TOKENCRAFT_SOURCE_REVISION").unwrap_or("unstamped")
    );
    println!("Profile        {profile}");
    println!("Gateway API    http://localhost:{}", options.api_port);
    println!("Readiness      http://localhost:{}/ready", options.api_port);
    println!("State          {}", state.display());
    println!("PostgreSQL log {}", state.join("postgres.log").display());

    let mut passed = report(
        "State directory",
        check_state(&state),
        "Choose an empty or initialized private directory with --state-dir.",
    );
    passed &= report(
        "PostgreSQL 17 tools",
        check_postgres().await,
        "Put the PostgreSQL 17 server bin directory on PATH (for example, brew --prefix postgresql@17).",
    );
    passed &= report(
        "Gateway executable",
        check_gateway(options).await,
        "Use the matching native archive or run from a source checkout with its pinned Rust toolchain.",
    );

    let mut listeners = vec![("API", options.api_port), ("PostgreSQL", options.db_port)];
    if options.profile.is_none() {
        listeners.push(("Connector", options.connector_port));
    }
    if let Some(console) = &options.console_dir {
        listeners.push(("Console", options.web_port));
        passed &= report(
            "Console files",
            ensure_file(&console.join("index.html")),
            "Point --console-dir to the compiled console directory.",
        );
    }
    if let Some(profile) = &options.profile {
        passed &= report(
            "Catalog",
            ensure_file(&profile.join("catalog.json")),
            "Choose a reviewed catalog directory with --profile.",
        );
    }
    for (label, path) in [
        ("Webhook registry", &options.webhook_config),
        ("Workflow tool registry", &options.workflow_tools),
    ] {
        if let Some(path) = path {
            passed &= report(
                label,
                ensure_file(path),
                "Point the option at a local file.",
            );
        }
    }
    for (name, port) in listeners {
        let result = TcpListener::bind((HOST, port))
            .map(|listener| {
                drop(listener);
                format!("{HOST}:{port}")
            })
            .with_context(|| format!("{HOST}:{port} is unavailable"));
        passed &= report(
            name,
            result,
            "Stop the existing listener or choose another port in the matching dev command.",
        );
    }
    ensure!(passed, "preflight failed. See the checks above");
    println!("Preflight passed. Run tokencraft dev with the same options.");
    Ok(())
}

fn report(label: &str, result: Result<String>, remedy: &str) -> bool {
    match result {
        Ok(detail) => {
            println!("OK    {label}: {detail}");
            true
        }
        Err(error) => {
            eprintln!("CHECK {label}: {error:#}\n      {remedy}");
            false
        }
    }
}

fn check_state(path: &Path) -> Result<String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir() && metadata.permissions().mode() & 0o777 == 0o700,
                "the existing state directory must be a directory with mode 0700"
            );
            let initialized = path.join("dev-keys.json").is_file();
            if !initialized {
                for entry in fs::read_dir(path)? {
                    ensure!(
                        entry?.file_name() == ".tokencraft.lock",
                        "the directory contains files outside an initialized dev state"
                    );
                }
            }
            Ok(if initialized {
                "existing private directory"
            } else {
                "empty private directory"
            }
            .into())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            Ok("will be created on startup".into())
        }
        Err(error) => Err(error).context("inspect the selected state directory"),
    }
}

async fn check_postgres() -> Result<String> {
    let directory = timeout(Duration::from_secs(5), postgres_tools())
        .await
        .context("timed out locating PostgreSQL tools")??;
    let mut command = Command::new(directory.join("postgres"));
    command
        .arg("--version")
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(Duration::from_secs(5), command.output())
        .await
        .context("timed out reading the PostgreSQL version")??;
    let version = String::from_utf8(output.stdout)?;
    let version = version.trim();
    ensure!(
        output.status.success()
            && version
                .split_whitespace()
                .nth(2)
                .and_then(|value| value.split('.').next())
                == Some("17"),
        "expected PostgreSQL 17 at {}",
        directory.display()
    );
    Ok(format!("{version} at {}", directory.display()))
}

async fn check_gateway(options: &Options) -> Result<String> {
    let launcher = env::current_exe()?;
    if let Some(binary) = &options.gateway_bin {
        return check_executable(binary);
    }
    if let Some(binary) = packaged::gateway(&launcher).await? {
        return check_executable(&binary);
    }
    if let Some(workspace) = source_workspace()? {
        let cargo = PathBuf::from(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        let available = if cargo.is_absolute() || cargo.components().count() > 1 {
            executable(&workspace.join(cargo))
        } else {
            env::split_paths(&env::var_os("PATH").unwrap_or_default())
                .any(|dir| executable(&workspace.join(dir).join(&cargo)))
        };
        ensure!(available, "Cargo is missing");
        return Ok(format!(
            "Cargo build in {} using rust-toolchain.toml",
            workspace.display()
        ));
    }
    check_executable(&launcher.with_file_name("api-gateway"))
}

fn check_executable(path: &Path) -> Result<String> {
    ensure!(
        executable(path),
        "{} is missing or cannot run",
        path.display()
    );
    Ok(path.canonicalize()?.display().to_string())
}

fn ensure_file(path: &Path) -> Result<String> {
    ensure!(path.is_file(), "{} is missing", path.display());
    Ok(path.display().to_string())
}
