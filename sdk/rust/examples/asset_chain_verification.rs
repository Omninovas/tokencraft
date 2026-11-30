use std::{env, error::Error};

use tokencraft_sdk::{
    ArtifactLocation, AssetReference, AssetSource, InputKind, OperationInput, OperationKind,
    OutputFormat, QuoteInput, QuoteOptions, RequestStatus, SubmitOptions, TokenCraftClient,
    WaitOptions, Workload,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let base_url =
        env::var("TOKENCRAFT_BASE_URL").unwrap_or_else(|_| "http://localhost:4000".into());
    let api_key = env::var("TOKENCRAFT_API_KEY")?;
    let image_model = env::var("TOKENCRAFT_IMAGE_MODEL")?;
    let video_model = env::var("TOKENCRAFT_VIDEO_MODEL")?;
    let run_key = env::var("TOKENCRAFT_VERIFICATION_KEY")?;
    let client_ref = env::var("TOKENCRAFT_VERIFICATION_CLIENT_REF").ok();
    let quote_options = QuoteOptions {
        client_ref: client_ref.as_deref(),
        ..QuoteOptions::default()
    };
    let client = TokenCraftClient::new(&base_url, Some(&api_key))?
        .with_app_ref("studio")
        .with_submit_max_attempts(2)?;

    let source = if let Some(path) = env::var_os("TOKENCRAFT_SOURCE_PNG") {
        let png = tokio::fs::read(path).await?;
        let asset = client
            .upload_asset("image/png", png, client_ref.as_deref())
            .await?;
        AssetSource::Upload { id: asset.id }
    } else {
        AssetSource::Artifact {
            request_id: env::var("TOKENCRAFT_SOURCE_REQUEST_ID")?,
            slot: 0,
        }
    };
    let mut edit = OperationInput::new(OperationKind::ImageEdit);
    edit.assets.push(AssetReference {
        kind: InputKind::SourceImage,
        source,
    });
    edit.output.format = Some(OutputFormat::Png);
    let quote = client
        .quote_operation(
            &QuoteInput {
                model: image_model,
                workload: Workload::Image {
                    count: 1,
                    aspect_ratio: "1:1".into(),
                    max_relative_error_bps: None,
                },
                provider: None,
                max_total_usd_nanos: None,
            },
            &edit,
            quote_options,
        )
        .await?;
    if quote.selected_offer_id.is_none() {
        return Err("no eligible offer for the image edit".into());
    }
    let edit_key = format!("{run_key}-edit");
    let edit_options = || {
        let mut options = SubmitOptions::new(&edit_key);
        options.client_ref = client_ref.as_deref();
        options.image_prompt = Some("Replace the background with a flat blue sky");
        options
    };
    let edited = client.submit(&quote, edit_options()).await?;
    let replay = client.submit(&quote, edit_options()).await?;
    if edited.id != replay.id {
        return Err("repeating the image edit returned a different request ID".into());
    }
    if client
        .wait(&edited.id, WaitOptions::default())
        .await?
        .status
        != RequestStatus::Succeeded
    {
        return Err("the image edit did not succeed".into());
    }
    let edit_result = client.image_result(&edited.id).await?;
    let source = edit_result
        .result
        .images
        .first()
        .and_then(|image| image.artifact.as_ref())
        .ok_or("image edit did not publish a scoped artifact")?;

    let mut animate = OperationInput::new(OperationKind::ImageToVideo);
    animate.assets.push(AssetReference {
        kind: InputKind::FirstFrame,
        source: AssetSource::Artifact {
            request_id: edited.id.clone(),
            slot: source.slot,
        },
    });
    animate.output.format = Some(OutputFormat::Mp4);
    animate.output.style = env::var("TOKENCRAFT_VIDEO_STYLE").ok();
    let quote = client
        .quote_operation(
            &QuoteInput {
                model: video_model,
                workload: Workload::Video {
                    duration_seconds: 5,
                    aspect_ratio: "16:9".into(),
                    resolution: "720p".into(),
                    max_relative_error_bps: None,
                },
                provider: None,
                max_total_usd_nanos: None,
            },
            &animate,
            quote_options,
        )
        .await?;
    let selected_offer = quote
        .selected_offer_id
        .as_deref()
        .ok_or("no eligible offer for image-to-video")?;
    let output = quote
        .candidates
        .iter()
        .find(|candidate| candidate.offer_id == selected_offer)
        .and_then(|candidate| candidate.applied_output.as_ref())
        .ok_or("the video quote did not describe its applied output")?;
    if output.format != animate.output.format
        || animate
            .output
            .style
            .as_ref()
            .is_some_and(|style| output.style.as_ref() != Some(style))
    {
        return Err("the video quote did not preserve its required output settings".into());
    }
    let animation_key = format!("{run_key}-video");
    let mut video_options = SubmitOptions::new(&animation_key);
    video_options.client_ref = client_ref.as_deref();
    let video = client
        .submit_video(&quote, "Move the camera slowly to the left", video_options)
        .await?;
    if client.wait(&video.id, WaitOptions::default()).await?.status != RequestStatus::Succeeded {
        return Err("image-to-video did not succeed".into());
    }
    let video_file = client.video_result(&video.id).await?.result.video;
    if video_file.content_type != "video/mp4" {
        return Err("image-to-video published a non-MP4 artifact".into());
    }
    client
        .download_artifact(&video.id, &video_file.artifact, ArtifactLocation::Warm)
        .await?;
    println!("Verified image edit {} and video {}", edited.id, video.id);
    Ok(())
}
