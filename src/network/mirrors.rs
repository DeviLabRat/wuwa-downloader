use std::time::{Duration, Instant};

use reqwest::{Client, header::RANGE};
use tokio::task::JoinSet;

use crate::config::cfg::{Config, ResourceItem};
use crate::config::status::Status;
use crate::io::logging::{SharedLogFile, log_error};
use crate::network::client::{build_download_url, describe_error, remote_path};

const MIRROR_ROUNDS: usize = 2;
const MIRROR_ROUND_DELAY: Duration = Duration::from_secs(2);
const PROBE_BYTES: u64 = 256 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn try_mirrors<T>(
    mirrors: &[String],
    attempt: impl AsyncFn(&str) -> Result<T, String>,
) -> Result<T, String> {
    let mut last_error = "No mirrors available".to_string();
    for round in 0..MIRROR_ROUNDS {
        if round > 0 {
            tokio::time::sleep(MIRROR_ROUND_DELAY).await;
        }
        for mirror in mirrors {
            match attempt(mirror).await {
                Ok(value) => return Ok(value),
                Err(error) => last_error = error,
            }
        }
    }
    Err(last_error)
}

pub fn host(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| url.to_string())
}

async fn probe(client: &Client, url: &str) -> Result<Duration, String> {
    let started = Instant::now();
    let read = async {
        let mut response = client
            .get(url)
            .header(RANGE, format!("bytes=0-{}", PROBE_BYTES - 1))
            .send()
            .await?
            .error_for_status()?;
        let mut received = 0;
        while received < PROBE_BYTES
            && let Some(chunk) = response.chunk().await?
        {
            received += chunk.len() as u64;
        }
        Ok::<_, reqwest::Error>(())
    };
    match tokio::time::timeout(PROBE_TIMEOUT, read).await {
        Ok(Ok(())) => Ok(started.elapsed()),
        Ok(Err(error)) => Err(describe_error(&error)),
        Err(_) => Err(format!("no answer in {} s", PROBE_TIMEOUT.as_secs())),
    }
}

pub async fn sort_cdns_by_speed(
    client: &Client,
    config: &mut Config,
    resources: &[ResourceItem],
    log_file: &SharedLogFile,
) {
    if config.zip_bases.len() < 2 {
        return;
    }
    let urls: Vec<String> = if let Some(mirrors) = config.index_urls.first() {
        mirrors.clone()
    } else if let Some(item) = resources.iter().max_by_key(|item| item.size) {
        config
            .zip_bases
            .iter()
            .map(|base| build_download_url(base, &remote_path(item)))
            .collect()
    } else {
        return;
    };

    println!("{} Checking CDN speed...", Status::info());
    let mut tasks = JoinSet::new();
    for (index, url) in urls.into_iter().enumerate() {
        let client = client.clone();
        tasks.spawn(async move { (index, probe(&client, &url).await) });
    }
    let mut results = tasks.join_all().await;
    results
        .sort_by_key(|(index, result)| (result.as_ref().copied().unwrap_or(Duration::MAX), *index));

    for (index, result) in &results {
        let host = host(&config.zip_bases[*index]);
        match result {
            Ok(time) => println!("    {} - {} ms", host, time.as_millis()),
            Err(error) => {
                println!("    {} - {}", host, error);
                log_error(log_file, &format!("CDN check failed for {host}: {error}"));
            }
        }
    }

    let order: Vec<usize> = results.into_iter().map(|(index, _)| index).collect();
    for urls in config.index_urls.iter_mut().chain([&mut config.zip_bases]) {
        *urls = order.iter().map(|&i| urls[i].clone()).collect();
    }
}
