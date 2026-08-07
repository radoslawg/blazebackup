use crate::config::StorageSettings;
use anyhow::{Context, Result};
use google_drive3::hyper_rustls::HttpsConnectorBuilder;
use google_drive3::hyper_util::client::legacy::Client;
use google_drive3::{DriveHub, api::File};
use std::io::Read;
use std::path::{Path, PathBuf};
use yup_oauth2::{InstalledFlowAuthenticator, InstalledFlowReturnMethod};

const PART_SIZE: u64 = 2 * 1_073_741_824; // 2 GB

fn split_file_into_parts(filepath: &Path) -> Result<Vec<PathBuf>> {
    let filename = filepath
        .file_name()
        .context("filepath has no filename")?
        .to_string_lossy();
    let parent = filepath.parent().context("filepath has no parent")?;

    let mut source = std::fs::File::open(filepath)?;
    let mut parts = Vec::new();
    let mut part_num = 1u32;

    loop {
        let part_path = parent.join(format!("{}.{:03}", filename, part_num));
        let mut dest = std::fs::File::create(&part_path)?;

        let mut take = source.by_ref().take(PART_SIZE);
        let bytes_written = std::io::copy(&mut take, &mut dest)?;

        if bytes_written == 0 {
            drop(dest);
            let _ = std::fs::remove_file(&part_path);
            break;
        }

        parts.push(part_path);
        part_num += 1;

        if bytes_written < PART_SIZE {
            break;
        }
    }

    Ok(parts)
}

pub async fn upload_file(filepath: &Path, storage: &StorageSettings) -> Result<()> {
    let secret = yup_oauth2::read_application_secret(&storage.credentials).await?;

    let auth = InstalledFlowAuthenticator::builder(secret, InstalledFlowReturnMethod::HTTPRedirect)
        .persist_tokens_to_disk(&storage.tokens_cache)
        .build()
        .await?;

    let client = Client::builder(google_drive3::hyper_util::rt::TokioExecutor::new()).build(
        HttpsConnectorBuilder::new()
            .with_native_roots()?
            .https_or_http()
            .enable_http1()
            .build(),
    );

    let hub = DriveHub::new(client, auth);

    let file_size = std::fs::metadata(filepath)?.len();

    let (parts, is_split) = if file_size > PART_SIZE {
        let fp = filepath.to_path_buf();
        let split_parts = tokio::task::spawn_blocking(move || split_file_into_parts(&fp))
            .await
            .context("Panic in file splitting task")??;
        (split_parts, true)
    } else {
        (vec![filepath.to_path_buf()], false)
    };

    let mut results = vec![];

    for part_path in parts.clone() {
        let folder_id = storage.folder_id.clone();
        let file_metadata = File {
            name: Some(
                part_path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
            parents: Some(vec![folder_id]),
            ..File::default()
        };

        let file_to_upload = std::fs::File::open(&part_path)?;
        let mime_type = mime_guess::from_path(&part_path)
            .first_or_octet_stream()
            .to_string();

        println!("Uploading {:?} to Google Drive...", part_path);

        let result = hub
            .files()
            .create(file_metadata)
            .upload(file_to_upload, mime_type.parse()?)
            .await;

        results.push(match result {
            Ok((_response, uploaded_file)) => {
                println!(
                    "Success! File ID: {:?}",
                    uploaded_file.id.unwrap_or_default()
                );
                Ok(())
            }
            Err(e) => Err(anyhow::anyhow!("Upload failed: {:?}", e)),
        });
    }

    if is_split {
        for part_path in &parts {
            let _ = std::fs::remove_file(part_path);
        }
    }

    if let Some(Err(e)) = results.into_iter().find(|el| el.is_err()) {
        Err(e)
    } else {
        Ok(())
    }
}
