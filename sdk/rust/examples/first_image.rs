use std::{env, fs::OpenOptions, io::Write, path::PathBuf};

use tokencraft_sdk::{
    ArtifactLocation, QuoteInput, RequestStatus, SubmitOptions, TokenCraftClient, WaitOptions,
    Workload,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base_url =
        env::var("TOKENCRAFT_BASE_URL").unwrap_or_else(|_| "http://localhost:4000".into());
    let port = base_url
        .strip_prefix("http://localhost:")
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port >= 1024);
    if port.is_none() {
        return Err("Use the local TokenCraft fixture URL".into());
    }
    let key = env::var("TOKENCRAFT_API_KEY")?;
    let request_key = env::var("TOKENCRAFT_REQUEST_KEY")?;
    let image_path =
        PathBuf::from(env::var_os("TOKENCRAFT_OUTPUT_DIR").unwrap_or_else(|| ".".into()))
            .join("image.png");
    let client = TokenCraftClient::new(&base_url, Some(&key))?;
    let catalog = client.models().await?;
    if !catalog
        .models
        .iter()
        .any(|model| model.id == "example_image")
    {
        return Err("The scoped catalog is missing the example_image fixture".into());
    }
    let quote = client
        .quote(&QuoteInput {
            model: "example_image".into(),
            workload: Workload::Image {
                count: 1,
                aspect_ratio: "1:1".into(),
                max_relative_error_bps: None,
            },
            provider: None,
            max_total_usd_nanos: None,
        })
        .await?;
    let submit_options = || {
        let mut options = SubmitOptions::new(&request_key);
        options.image_prompt = Some("A paper lantern under a starry sky.");
        options
    };
    let receipt = client.submit(&quote, submit_options()).await?;
    let replay = client.submit(&quote, submit_options()).await?;
    if (receipt.id.as_str(), receipt.status_url.as_str())
        != (replay.id.as_str(), replay.status_url.as_str())
    {
        return Err("The replay did not return the original receipt".into());
    }
    let request_id = &receipt.id;
    println!("Request {request_id}");
    println!("Trace {base_url}{}/trace", receipt.status_url);
    let request = client.wait(request_id, WaitOptions::default()).await?;
    if request.status != RequestStatus::Succeeded {
        return Err(format!("Request {request_id} ended as {:?}", request.status).into());
    }
    let trace = client.trace(request_id).await?;
    if trace
        .evidence
        .routing
        .as_ref()
        .map(|routing| routing.attempts.len())
        != Some(1)
    {
        return Err(format!("Expected one provider attempt for {request_id}").into());
    }
    let result = client.image_result(request_id).await?;
    let artifact = result
        .result
        .images
        .first()
        .and_then(|image| image.artifact.as_ref())
        .ok_or("The result is missing its artifact reference")?;
    let png = client
        .download_artifact(request_id, artifact, ArtifactLocation::Warm)
        .await?;
    if png.content_type != "image/png" {
        return Err("The fixture did not return a PNG".into());
    }
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&image_path)?
        .write_all(&png.bytes)?;
    println!("Verified PNG {}", image_path.display());
    Ok(())
}
