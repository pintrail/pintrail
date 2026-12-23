//! Bounded local PDF rendering and text recognition.

use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const TEXT_OUTPUT_LIMIT: usize = 512 * 1024;

pub async fn pdf_page(pdf: &[u8], page: i32) -> anyhow::Result<String> {
    let page = page.to_string();
    // Render just this page with a bounded image size before handing it to OCR.
    let pixels = run(
        "pdftoppm",
        &[
            "-png",
            "-gray",
            "-scale-to",
            "2400",
            "-f",
            &page,
            "-l",
            &page,
            "-singlefile",
            "-",
        ],
        pdf,
        8 * 1024 * 1024,
        Duration::from_secs(10),
    )
    .await?;
    recognize(&pixels, "3").await
}

pub async fn image(image: &[u8]) -> anyhow::Result<String> {
    // Signs and labels can have sparse text anywhere in a photograph.
    recognize(image, "11").await
}

async fn recognize(pixels: &[u8], segmentation: &str) -> anyhow::Result<String> {
    let output = run(
        "tesseract",
        &["stdin", "stdout", "-l", "eng", "--psm", segmentation],
        pixels,
        TEXT_OUTPUT_LIMIT,
        Duration::from_secs(12),
    )
    .await?;
    Ok(String::from_utf8(output)?)
}

pub async fn run(
    program: &str,
    args: &[&str],
    input: &[u8],
    output_limit: usize,
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .env("OMP_THREAD_LIMIT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("start {program}"))?;
    let mut stdin = child.stdin.take().context("subprocess stdin")?;
    let mut stdout = child
        .stdout
        .take()
        .context("subprocess stdout")?
        .take((output_limit + 1) as u64);
    tokio::time::timeout(timeout, async {
        let mut output = Vec::new();
        // Read while writing so a full output pipe cannot block the input.
        tokio::try_join!(
            async move {
                stdin.write_all(input).await?;
                stdin.shutdown().await
            },
            stdout.read_to_end(&mut output),
        )?;
        anyhow::ensure!(
            output.len() <= output_limit,
            "{program} exceeded its output limit"
        );
        anyhow::ensure!(
            child.wait().await?.success(),
            "{program} could not read the file"
        );
        Ok(output)
    })
    .await
    .with_context(|| format!("{program} timed out"))?
}
