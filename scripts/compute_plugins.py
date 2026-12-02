"""Validate the compute plugin catalog and its deployment files."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
from tempfile import TemporaryDirectory


DIRECTORY = Path("plugins/providers/compute")
CATALOG = DIRECTORY / "catalog.json"
DEFAULT_ADAPTER = "openai_compatible_chat"
PROFILE_BINDINGS = {
    "openai_compatible_chat": "chat-bindings.json",
    "connector_queue": "connector-bindings.json",
}
PLUGIN_ID = re.compile(r"[a-z0-9]+(?:[-_][a-z0-9]+)*")
ASSET_PATH = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]*(?:/[A-Za-z0-9][A-Za-z0-9_.-]*)*")
BINDING_KEY = re.compile(r"TOKENCRAFT_LOCAL_CHAT_KEY_[A-Z0-9_]+")
CONNECTOR_KEY = re.compile(r"TOKENCRAFT_CONNECTOR_TOKEN_[A-Z0-9_]+")
ADAPTER_FIXTURES = {
    "openai_compatible_chat": (DIRECTORY / "examples/two-target-chat/catalog.json",
                               "TOKENCRAFT_LOCAL_CHAT_BINDINGS", ("--region", "test-region")),
    "connector_queue": (Path("examples/connector/catalog.json"), "TOKENCRAFT_CONNECTORS", ()),
}


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def catalog_plugins(root):
    catalog = read_json(root / CATALOG)
    if not isinstance(catalog, dict) or catalog.get("version") != 1 or not isinstance(catalog.get("plugins"), list):
        raise ValueError("Expected a version 1 compute plugin catalog.")
    seen = set()
    for plugin in catalog["plugins"]:
        plugin_id = plugin["id"]
        if not PLUGIN_ID.fullmatch(plugin_id) or plugin_id in seen:
            raise ValueError(f"Invalid or duplicate compute plugin ID: {plugin_id!r}")
        if not re.fullmatch(r"\d+\.\d+\.\d+", plugin["version"]):
            raise ValueError(f"Expected a major.minor.patch version for {plugin_id}.")
        kind = plugin.get("kind", "profile")
        if kind not in ("profile", "provider"):
            raise ValueError(f"Invalid kind for compute plugin {plugin_id}.")
        fields = ("name", "support") + (("model", "runtime") if kind == "profile" else ())
        for field in fields:
            if not isinstance(plugin.get(field), str) or not plugin[field].strip():
                raise ValueError(f"Missing {field} for compute plugin {plugin_id}.")
        deployment = plugin.get("deployment")
        if kind == "provider":
            adapters = plugin.get("adapters")
            if (not isinstance(adapters, list) or not adapters or len(adapters) != len(set(adapters))
                    or any(adapter not in ADAPTER_FIXTURES for adapter in adapters)
                    or any(field in plugin for field in ("model", "runtime", "deployment"))):
                raise ValueError(f"Invalid endpoint adapters for compute provider {plugin_id}.")
        elif (plugin.get("adapter", DEFAULT_ADAPTER) not in PROFILE_BINDINGS
                or not isinstance(plugin.get("assets", []), list)):
            raise ValueError(f"Invalid adapter or assets for compute profile {plugin_id}.")
        elif deployment is not None and (not isinstance(deployment, dict)
                                      or not isinstance(deployment.get("assets"), list)
                                      or not isinstance(deployment.get("profiles"), dict)):
            raise ValueError(f"Invalid Compose deployment for compute plugin {plugin_id}.")
        seen.add(plugin_id)
        yield plugin


def plugin_files(root):
    """Return the catalog and its explicitly declared release inputs."""
    yield CATALOG
    for plugin in catalog_plugins(root):
        directory = DIRECTORY / plugin["id"]
        deployment = plugin.get("deployment")
        files = ("README.md",)
        if plugin.get("kind") != "provider":
            files += ("catalog.json", PROFILE_BINDINGS[plugin.get("adapter", DEFAULT_ADAPTER)], *plugin.get("assets", []))
        if deployment is not None:
            files += (deployment["compose"], *deployment["assets"], *deployment["profiles"].values())
        for name in files:
            if not ASSET_PATH.fullmatch(name):
                raise ValueError(f"Invalid path in compute plugin {plugin['id']}: {name!r}")
            path = directory / name
            if not (root / path).resolve().is_relative_to(root.resolve()):
                raise ValueError(f"Compute plugin asset escapes the repository: {path}")
            yield path


def fixture_environment(bindings_file):
    """Supply disposable values for the binding's declared credentials."""
    env = {"LC_ALL": "C"}
    for binding in read_json(bindings_file)["bindings"]:
        for endpoint in (binding, *binding.get("targets", [])):
            for field, pattern in (("key_env", BINDING_KEY), ("token_env", CONNECTOR_KEY)):
                if (key := endpoint.get(field)) is not None:
                    if not pattern.fullmatch(key):
                        raise ValueError(f"Invalid credential reference in {bindings_file}")
                    env[key] = "0" * 64
    return env


def check_bindings(gateway, catalog, bindings, config_env):
    env = {**fixture_environment(bindings), config_env: str(bindings)}
    subprocess.run([gateway, "catalog", "check-bindings", "--catalog", catalog],
                   cwd=catalog.parent, env=env, check=True, stdout=subprocess.DEVNULL, timeout=15)


def prepare_binding(gateway, provider, catalog, offer, bindings, *options):
    with bindings.open("wb") as out:
        subprocess.run([gateway, "catalog", "prepare-compute-binding", "--provider", provider,
                        "--catalog", catalog, "--offer", offer, "--endpoint", "https://fixture.invalid",
                        *options],
                       env={"LC_ALL": "C"}, check=True, stdout=out, timeout=15)


def verify_provider(root, gateway, plugin):
    with TemporaryDirectory(prefix="tc-compute-plugin-") as directory:
        directory = Path(directory)
        bindings = directory / "bindings.json"
        provider = plugin["id"]
        for adapter in plugin["adapters"]:
            catalog, config_env, options = ADAPTER_FIXTURES[adapter]
            catalog = root / catalog
            offer = next(item for item in read_json(catalog)["offers"] if item["adapter"] == adapter)
            prepare_binding(gateway, provider, catalog, offer["id"], bindings, *options)
            check_bindings(gateway, catalog, bindings, config_env)

            if adapter == "openai_compatible_chat":
                base_file = catalog.with_name("chat-bindings.json")
                base = read_json(base_file)
                stack = next(item for item in base["bindings"] if item["name"] == offer["local_binding"])
                prepare_binding(gateway, provider, catalog, offer["id"], bindings,
                                "--base", base_file, "--priority", "30", *options)
                candidate = read_json(bindings)
                merged = next(item for item in candidate["bindings"] if item["name"] == stack["name"])
                targets = merged["targets"]
                if (candidate["cell"] != base["cell"] or targets[:-1] != stack["targets"]
                        or targets[-1]["id"] != provider or targets[-1]["priority"] != 30
                        or targets[-1]["location"]["cloud"] != provider):
                    raise ValueError(f"{provider} did not append a standby to the existing chat pool")
            else:
                base_file = directory / "queue-base.json"
                base = read_json(catalog.with_name("bindings.json"))
                prior = base["bindings"][0]
                prior.update(name="previous-connector", drain_only=True)
                base_file.write_text(json.dumps(base), encoding="utf-8")
                prepare_binding(gateway, provider, catalog, offer["id"], bindings,
                                "--base", base_file, "--revision", "v2", *options)
                entries = read_json(bindings)["bindings"]
                if entries[:-1] != base["bindings"] or entries[-1]["revision"] != "v2":
                    raise ValueError(f"{provider} did not append a queue binding after the existing connector")
            check_bindings(gateway, catalog, bindings, config_env)


def verify_plugins(root, *, gateway=None, compose=None):
    missing = [path.as_posix() for path in plugin_files(root) if not (root / path).is_file()]
    if missing:
        raise ValueError("Missing compute plugin files:\n" + "\n".join(missing))
    for plugin in catalog_plugins(root):
        if plugin.get("kind") == "provider":
            if gateway is not None:
                verify_provider(root, gateway, plugin)
            print(f"PASS compute provider {plugin['id']} {plugin['version']}")
            continue
        directory = root / DIRECTORY / plugin["id"]
        adapter = plugin.get("adapter", DEFAULT_ADAPTER)
        bindings = directory / PROFILE_BINDINGS[adapter]
        env = fixture_environment(bindings)
        if gateway is not None:
            check_bindings(gateway, directory / "catalog.json", bindings, ADAPTER_FIXTURES[adapter][1])
        deployment = plugin.get("deployment")
        if compose is not None and deployment is not None:
            base = [*compose, "--env-file", "/dev/null", "-f", deployment["compose"]]
            compose_env = {"PATH": os.environ.get("PATH", os.defpath), "HOME": str(Path.home()), **env}
            for overlay in tuple(deployment["profiles"].values()) or (None,):
                files = [*base, "-f", overlay] if overlay is not None else base
                subprocess.run([*files, "config", "--quiet"],
                               cwd=directory, env=compose_env, check=True, timeout=30)
        print(f"PASS compute plugin {plugin['id']} {plugin['version']}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--gateway", type=Path, help="Run binding preflight with this api-gateway executable")
    parser.add_argument("--compose", nargs="+", metavar="COMMAND", help="Validate Compose profiles with this command")
    args = parser.parse_args()
    try:
        verify_plugins(Path(__file__).resolve().parents[1],
                       gateway=args.gateway.resolve() if args.gateway else None, compose=args.compose)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        parser.exit(1, f"Compute plugin validation failed: {error}\n")


if __name__ == "__main__":
    main()
