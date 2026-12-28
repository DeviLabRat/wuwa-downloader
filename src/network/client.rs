use colored::Colorize;
use indicatif::ProgressBar;
use reqwest::header::{RANGE, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;
use std::{
    error::Error,
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime},
};
use tokio::io::AsyncWriteExt;
use tokio::time::{Instant, sleep, sleep_until};

use crate::config::cfg::{Config, ResourceItem};
use crate::config::status::Status;
use crate::download::progress::DownloadProgress;
use crate::io::file::{file_size, get_filename, part_path, resource_local_path};
use crate::io::logging::{SharedLogFile, log_error};
use crate::io::util::{ask_choice, clear_screen, get_version, read_line};
use crate::network::mirrors::{host, try_mirrors};

const INDEX_URL: &str = "https://gist.githubusercontent.com/DeviLabRat/5fa94fba3dcd269744c4f8dd107916a2/raw/9a4f6f39b68ac6280a026c606c932e3a181a3ffd/wuwa.json";
const MAX_RETRIES: u32 = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const JSON_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const PROGRESS_THRESHOLD: u64 = 1024 * 1024;

pub fn build_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .http1_only()
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {}", describe_error(&e)))
}

pub fn describe_error(error: &reqwest::Error) -> String {
    let mut text = if error.is_timeout() {
        format!("Timeout: {error}")
    } else {
        error.to_string()
    };
    let mut source = error.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

enum AttemptResult {
    Completed,
    Retryable {
        error: String,
        retry_after: Option<Duration>,
    },
    RangeNotSatisfiable,
    RangeUnsupported,
    HttpError(String),
    Interrupted,
}

impl AttemptResult {
    fn retryable(error: String) -> Self {
        Self::Retryable {
            error,
            retry_after: None,
        }
    }
}

enum CdnDownloadResult {
    Success,
    RetryWithoutResume,
    Failed(String),
    Interrupted,
}

pub fn build_download_url(base_url: &str, dest: &str) -> String {
    format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        dest.trim_start_matches('/')
    )
}

pub async fn fetch_json(client: &Client, url: &str) -> Result<Value, String> {
    let response = client
        .get(url)
        .timeout(JSON_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Network error: {}", describe_error(&e)))?;

    if !response.status().is_success() {
        return Err(format!("Server error: HTTP {}", response.status()));
    }

    let text = response
        .text()
        .await
        .map_err(|e| format!("Error reading response: {}", describe_error(&e)))?;
    serde_json::from_str(&text).map_err(|e| format!("Invalid JSON: {}", e))
}

pub async fn fetch_index<T>(
    client: &Client,
    mirrors: &[String],
    log_file: &SharedLogFile,
    parse: impl Fn(&Value) -> Result<T, String>,
) -> Result<T, String> {
    println!("{} Fetching index file...", Status::info());

    let index = try_mirrors(mirrors, async |url| {
        let result = fetch_json(client, url).await.and_then(|data| parse(&data));
        if let Err(error) = &result {
            log_error(log_file, &format!("Index file {url} failed: {error}"));
        }
        result
    })
    .await
    .map_err(|e| format!("Error fetching index file: {}", e))?;

    println!("{} Index file downloaded successfully", Status::success());
    Ok(index)
}

async fn wait_for_stop(should_stop: &AtomicBool) {
    while !should_stop.load(Ordering::SeqCst) {
        sleep(Duration::from_millis(100)).await;
    }
}

fn is_retryable(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

fn retry_after(response: &Response) -> Option<Duration> {
    let seconds = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    Some(Duration::from_secs(seconds.trim().parse().ok()?).min(MAX_RETRY_AFTER))
}

fn backoff(failures: u32) -> Duration {
    let jitter = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos()
        % 250;
    Duration::from_secs(1 << failures.saturating_sub(1).min(5))
        + Duration::from_millis(jitter.into())
}

struct Transfer<'a> {
    client: &'a Client,
    should_stop: &'a AtomicBool,
    progress: &'a DownloadProgress,
    total_pb: &'a ProgressBar,
    task_pb: &'a ProgressBar,
    log_file: &'a SharedLogFile,
    name: String,
    remote_path: String,
    part: &'a Path,
    expected_size: Option<u64>,
    counted_bytes: u64,
}

impl Transfer<'_> {
    async fn set_position(&mut self, position: u64) {
        self.task_pb.set_position(position);
        if self.expected_size.is_none() {
            return;
        }
        if position >= self.counted_bytes {
            self.progress
                .add_downloaded_bytes(self.total_pb, position - self.counted_bytes)
                .await;
        } else {
            self.progress
                .rollback_downloaded_bytes(self.total_pb, self.counted_bytes - position)
                .await;
        }
        self.counted_bytes = position;
    }

    async fn discard_part(&mut self) {
        let _ = tokio::fs::remove_file(self.part).await;
        self.set_position(0).await;
    }

    async fn attempt(&mut self, url: &str, allow_resume: bool) -> AttemptResult {
        let local_size = if allow_resume {
            file_size(self.part).await
        } else {
            0
        };
        if local_size > 0
            && let Some(expected) = self.expected_size
        {
            if local_size == expected {
                self.set_position(local_size).await;
                return AttemptResult::Completed;
            }
            if local_size > expected {
                return AttemptResult::RangeNotSatisfiable;
            }
        }

        let mut request = self.client.get(url);
        if local_size > 0 {
            request = request.header(RANGE, format!("bytes={}-", local_size));
        }

        let response = tokio::select! {
            _ = wait_for_stop(self.should_stop) => return AttemptResult::Interrupted,
            response = request.send() => match response {
                Ok(response) => response,
                Err(e) => return AttemptResult::retryable(format!("Network error: {}", describe_error(&e))),
            },
        };

        let status = response.status();
        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            return AttemptResult::RangeNotSatisfiable;
        }
        if is_retryable(status) {
            return AttemptResult::Retryable {
                error: format!("HTTP error: {}", status),
                retry_after: retry_after(&response),
            };
        }
        if !status.is_success() {
            return AttemptResult::HttpError(format!("HTTP error: {}", status));
        }
        if local_size > 0 && status != StatusCode::PARTIAL_CONTENT {
            return AttemptResult::RangeUnsupported;
        }

        let mut options = tokio::fs::OpenOptions::new();
        options.create(true);
        if local_size > 0 {
            options.append(true);
        } else {
            options.write(true).truncate(true);
        }
        let mut file = match options.open(self.part).await {
            Ok(file) => file,
            Err(e) => return AttemptResult::retryable(format!("File open error: {}", e)),
        };
        self.set_position(local_size).await;

        let result = self.receive(response, &mut file, local_size).await;
        match file.flush().await {
            Ok(()) => result,
            Err(e) => AttemptResult::retryable(format!("File flush error: {}", e)),
        }
    }

    async fn receive(
        &mut self,
        mut response: Response,
        file: &mut tokio::fs::File,
        mut position: u64,
    ) -> AttemptResult {
        loop {
            let chunk = tokio::select! {
                _ = wait_for_stop(self.should_stop) => return AttemptResult::Interrupted,
                chunk = response.chunk() => chunk,
            };
            let chunk = match chunk {
                Ok(Some(chunk)) => chunk,
                Ok(None) => return AttemptResult::Completed,
                Err(e) => {
                    return AttemptResult::retryable(format!("Read error: {}", describe_error(&e)));
                }
            };
            if let Err(e) = file.write_all(&chunk).await {
                return AttemptResult::retryable(format!("Write error: {}", e));
            }
            position += chunk.len() as u64;
            self.set_position(position).await;
        }
    }

    async fn download_from_cdns(
        &mut self,
        config: &Config,
        allow_resume: bool,
        pipeline_attempt: usize,
    ) -> CdnDownloadResult {
        struct Cdn {
            host: String,
            url: String,
            failures: u32,
            ready_at: Instant,
        }

        let mut cdns: Vec<Cdn> = config
            .zip_bases
            .iter()
            .cycle()
            .skip(pipeline_attempt)
            .take(config.zip_bases.len())
            .map(|base| Cdn {
                host: host(base),
                url: build_download_url(base, &self.remote_path),
                failures: 0,
                ready_at: Instant::now(),
            })
            .collect();
        let mut best_size = if allow_resume {
            file_size(self.part).await
        } else {
            0
        };
        let mut saw_range_unsupported = false;
        let mut last_error = "No CDN available".to_string();

        loop {
            let now = Instant::now();
            let Some(index) =
                (0..cdns.len()).min_by_key(|&i| (cdns[i].ready_at.max(now), cdns[i].failures, i))
            else {
                break;
            };
            tokio::select! {
                biased;
                _ = wait_for_stop(self.should_stop) => return CdnDownloadResult::Interrupted,
                _ = sleep_until(cdns[index].ready_at) => {}
            }

            let result = self.attempt(&cdns[index].url, allow_resume).await;
            let cdn = &mut cdns[index];
            let mut give_up = false;
            let error = match result {
                AttemptResult::Completed => return CdnDownloadResult::Success,
                AttemptResult::Interrupted => return CdnDownloadResult::Interrupted,
                AttemptResult::Retryable { error, retry_after } => {
                    let size = file_size(self.part).await;
                    if size >= best_size + PROGRESS_THRESHOLD {
                        cdn.failures = 0;
                    } else {
                        cdn.failures += 1;
                    }
                    best_size = best_size.max(size);
                    cdn.ready_at =
                        Instant::now() + retry_after.unwrap_or_else(|| backoff(cdn.failures));
                    error
                }
                AttemptResult::RangeNotSatisfiable => {
                    cdn.failures += 1;
                    self.discard_part().await;
                    "Range not satisfiable, restarting file".to_string()
                }
                AttemptResult::RangeUnsupported => {
                    saw_range_unsupported = true;
                    give_up = true;
                    "Resuming is not supported".to_string()
                }
                AttemptResult::HttpError(error) => {
                    give_up = true;
                    error
                }
            };

            log_error(
                self.log_file,
                &format!("CDN {} failed for {}: {}", cdn.host, self.name, error),
            );
            self.task_pb
                .set_message(format!("retrying {}", get_filename(&self.name).yellow()));
            last_error = error;
            if give_up || cdn.failures >= MAX_RETRIES {
                cdns.remove(index);
            }
        }

        if saw_range_unsupported {
            CdnDownloadResult::RetryWithoutResume
        } else {
            CdnDownloadResult::Failed(last_error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn download_file(
    client: &Client,
    config: &Config,
    item: &ResourceItem,
    pipeline_attempt: usize,
    folder: &Path,
    log_file: &SharedLogFile,
    should_stop: &AtomicBool,
    progress: &DownloadProgress,
    total_pb: &ProgressBar,
    task_pb: &ProgressBar,
) -> bool {
    let path = resource_local_path(folder, &item.dest);
    let part = part_path(&path, item.md5.as_deref());

    if let Some(parent) = path.parent()
        && let Err(e) = tokio::fs::create_dir_all(parent).await
    {
        log_error(
            log_file,
            &format!("Directory error for {}: {}", item.dest, e),
        );
        return false;
    }

    let mut transfer = Transfer {
        client,
        should_stop,
        progress,
        total_pb,
        task_pb,
        log_file,
        name: item.dest.clone(),
        remote_path: item.dest.replace('\\', "/"),
        part: &part,
        expected_size: item.size,
        counted_bytes: 0,
    };

    let mut result = transfer
        .download_from_cdns(config, item.md5.is_some(), pipeline_attempt)
        .await;
    if let CdnDownloadResult::RetryWithoutResume = result {
        transfer.discard_part().await;
        result = transfer
            .download_from_cdns(config, false, pipeline_attempt)
            .await;
    }

    match result {
        CdnDownloadResult::Success => true,
        CdnDownloadResult::Interrupted => false,
        CdnDownloadResult::RetryWithoutResume => unreachable!("only possible when resuming"),
        CdnDownloadResult::Failed(error) => {
            log_error(
                log_file,
                &format!("All CDNs failed for {}: {}", item.dest, error),
            );
            transfer.set_position(0).await;
            false
        }
    }
}

pub fn ask_download_mode(_client: &Client) -> Result<String, String> {
    println!("\n{} Download Mode Selection", Status::info());
    println!(
        "{} 1. Latest game versions (from official sources)",
        Status::question()
    );
    println!(
        "{} 2. Custom version (provide resource URLs)",
        Status::question()
    );

    println!();

    let modes = ["latest", "custom"];
    let selected = ask_choice("Choose download mode", modes.len())?;
    Ok(modes[selected].to_string())
}

pub fn get_custom_config(_client: &Client) -> Result<Config, String> {
    println!("\n{} Custom Version Configuration", Status::info());

    print!("{} Enter resource.json URL: ", Status::question());
    io::stdout()
        .flush()
        .map_err(|e| format!("Failed to flush stdout: {}", e))?;

    let index_url = read_line().map_err(|e| format!("Failed to read input: {}", e))?;

    let index_url = index_url.trim();
    if index_url.is_empty() {
        return Err("Resource JSON URL cannot be empty".to_string());
    }

    let index_url = if index_url.starts_with("http://") || index_url.starts_with("https://") {
        index_url.to_string()
    } else {
        format!("https://{}", index_url)
    };

    print!(
        "{} Enter resource base path URL (ending with /zip): ",
        Status::question()
    );
    io::stdout()
        .flush()
        .map_err(|e| format!("Failed to flush stdout: {}", e))?;

    let base_url = read_line().map_err(|e| format!("Failed to read input: {}", e))?;

    let base_url = base_url.trim().to_string();
    if base_url.is_empty() {
        return Err("Resource base path URL cannot be empty".to_string());
    }

    let base_url = if base_url.starts_with("http://") || base_url.starts_with("https://") {
        base_url
    } else {
        format!("https://{}", base_url)
    };

    let base_url = if base_url.ends_with('/') {
        base_url
    } else {
        format!("{}/", base_url)
    };

    println!("\n{} Configuration loaded successfully", Status::success());
    Ok(Config {
        index_urls: vec![vec![index_url]],
        zip_bases: vec![base_url],
    })
}

pub async fn get_config(client: &Client) -> Result<Config, String> {
    let mode = ask_download_mode(client)?;

    if mode == "custom" {
        return get_custom_config(client);
    }

    let selected_index_url = fetch_gist(client).await?;

    clear_screen();
    println!("{} Fetching download configuration...", Status::info());

    let config = fetch_json(client, &selected_index_url).await?;

    if config.get("resourcePacks").is_some() {
        return parse_pack_config(&config, ask_texture_variant()?);
    }

    let has_default = config.get("default").is_some();
    let has_predownload = config.get("predownload").is_some();

    let selected_config = match (has_default, has_predownload) {
        (true, false) => {
            println!("{} Using default.config", Status::info());
            "default"
        }
        (false, true) => {
            println!("{} Using predownload.config", Status::info());
            "predownload"
        }
        (true, true) => {
            let configs = ["default", "predownload"];
            println!("1. default\n2. predownload");
            configs[ask_choice("Choose config to use", configs.len())?]
        }
        (false, false) => {
            return Err(
                "Neither default.config nor predownload.config found in response".to_string(),
            );
        }
    };

    let config_data = config
        .get(selected_config)
        .ok_or_else(|| format!("Missing {} config in response", selected_config))?;

    let base_config = config_data
        .get("config")
        .ok_or_else(|| format!("Missing config in {} response", selected_config))?;

    let base_url = base_config
        .get("baseUrl")
        .and_then(Value::as_str)
        .ok_or("Missing or invalid baseUrl")?;

    let index_file = base_config
        .get("indexFile")
        .and_then(Value::as_str)
        .ok_or("Missing or invalid indexFile")?;

    let mut cdn_urls = Vec::new();
    let mut cdn_list_opt = config_data.get("cdnList").and_then(Value::as_array);

    if cdn_list_opt.as_ref().map_or(true, |list| list.is_empty()) {
        let other_config = if selected_config == "default" {
            "predownload"
        } else {
            "default"
        };
        if let Some(other_data) = config.get(other_config) {
            if let Some(list) = other_data.get("cdnList").and_then(Value::as_array) {
                if !list.is_empty() {
                    println!(
                        "{} CDN list missing in '{}', but found in '{}'.",
                        Status::warning(),
                        selected_config,
                        other_config
                    );

                    loop {
                        print!(
                            "{} Do you want to use the CDN list from '{}'? [Y/n]: ",
                            Status::question(),
                            other_config
                        );
                        io::stdout()
                            .flush()
                            .map_err(|e| format!("Failed to flush stdout: {}", e))?;

                        let input =
                            read_line().map_err(|e| format!("Failed to read input: {}", e))?;
                        if input.is_empty() {
                            return Err("Input closed before CDN list selection".into());
                        }

                        match input.trim().to_lowercase().as_str() {
                            "y" | "yes" | "" => {
                                cdn_list_opt = Some(list);
                                break;
                            }
                            "n" | "no" => {
                                break;
                            }
                            _ => println!(
                                "{} Invalid choice, please press Enter for Yes, or 'n' for No",
                                Status::error()
                            ),
                        }
                    }
                }
            }
        }
    }

    if let Some(cdn_list) = cdn_list_opt {
        for cdn in cdn_list {
            if let Some(url) = cdn.get("url").and_then(Value::as_str) {
                cdn_urls.push(url.trim_end_matches('/').to_string());
            }
        }
    }

    if cdn_urls.is_empty() {
        println!("{} Please enter CDN URLs manually.", Status::info());
        print!("{} Enter CDN URLs (comma-separated): ", Status::question());
        io::stdout()
            .flush()
            .map_err(|e| format!("Failed to flush stdout: {}", e))?;

        let input = read_line().map_err(|e| format!("Failed to read input: {}", e))?;

        cdn_urls = input
            .trim()
            .split(',')
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }

    if cdn_urls.is_empty() {
        return Err("No valid CDN URLs found".to_string());
    }

    Ok(Config {
        index_urls: vec![mirror_urls(&cdn_urls, index_file)],
        zip_bases: mirror_urls(&cdn_urls, base_url),
    })
}

fn mirror_urls(cdns: &[String], path: &str) -> Vec<String> {
    cdns.iter()
        .map(|cdn| build_download_url(cdn, path))
        .collect()
}

pub async fn fetch_gist(client: &Client) -> Result<String, String> {
    let gist_data = fetch_json(client, INDEX_URL).await?;

    clear_screen();

    let entries = [
        ("live", "os", "Live - OS"),
        ("live", "cn", "Live - CN"),
        ("beta", "os", "Beta - OS"),
        ("beta", "cn", "Beta - CN"),
    ];

    println!("{} Available versions:", Status::info());

    for (i, (cat, ver, label)) in entries.iter().enumerate() {
        let index_url = get_version(&gist_data, cat, ver)?;

        let version_json = match fetch_json(client, &index_url).await {
            Ok(data) => data,
            Err(e) => {
                println!("{} Failed to fetch {}: {}", Status::warning(), index_url, e);
                Value::Null
            }
        };

        let version = version_json
            .get("default")
            .and_then(|d| d.get("config"))
            .and_then(|c| c.get("version"))
            .or_else(|| version_json.get("default").and_then(|d| d.get("version")))
            .or_else(|| version_json.pointer("/resourcePacks/common/version"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");

        println!("{}. {} ({})", i + 1, label, version);
    }

    let (category, region, _) = entries[ask_choice("Select version", entries.len())?];
    get_version(&gist_data, category, region)
}

fn ask_texture_variant() -> Result<&'static str, String> {
    println!("\n{} Texture quality:", Status::info());
    println!("1. SD (Standard)\n2. HD (High)\n3. UHD (Ultra High)");
    let textures = ["SD", "HD", "UHD"];
    let selected = ask_choice("Select textures", textures.len())?;
    Ok(textures[selected])
}

fn parse_pack_config(data: &Value, texture: &str) -> Result<Config, String> {
    let cdns: Vec<String> = data
        .get("cdnList")
        .and_then(Value::as_array)
        .ok_or("Missing CDN list")?
        .iter()
        .filter_map(|cdn| cdn.get("url").and_then(Value::as_str))
        .filter(|url| !url.is_empty())
        .map(str::to_string)
        .collect();
    if cdns.is_empty() {
        return Err("No valid CDN URLs found".to_string());
    }
    let pack_names = data
        .pointer(&format!("/bundles/{texture}/resourcePacks"))
        .and_then(Value::as_array)
        .ok_or_else(|| format!("Missing {texture} resource bundle"))?;

    let mut index_urls = Vec::new();
    let mut base_url: Option<&str> = None;
    for name in pack_names {
        let name = name.as_str().ok_or("Invalid resource pack name")?;
        let pack = data
            .pointer(&format!("/resourcePacks/{name}"))
            .ok_or_else(|| format!("Missing resource pack: {name}"))?;
        let field = |key: &str| {
            pack.get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("Missing or invalid {key} in resource pack {name}"))
        };
        let base = field("baseUrl")?;
        if base_url.is_some_and(|b| b != base) {
            return Err(format!("Resource pack {name} has a different baseUrl"));
        }
        base_url = Some(base);
        index_urls.push(mirror_urls(&cdns, field("indexFile")?));
    }
    let base_url = base_url.ok_or_else(|| format!("Empty {texture} resource bundle"))?;

    Ok(Config {
        index_urls,
        zip_bases: mirror_urls(&cdns, base_url),
    })
}
