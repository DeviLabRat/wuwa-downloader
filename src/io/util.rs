use serde_json::Value;
use std::{
    collections::{HashMap, hash_map::Entry},
    io,
    io::Write,
    sync::Arc,
    sync::atomic::AtomicBool,
    sync::atomic::{AtomicUsize, Ordering},
};

#[cfg(windows)]
use winconsole::console::clear;

use crate::{
    config::{
        cfg::{Checksum, DownloadOptions, ResourceItem},
        status::Status,
    },
    io::{
        file::safe_dest,
        logging::{SharedLogFile, log_error},
    },
};

pub fn parse_resources(data: &Value) -> Result<Vec<ResourceItem>, String> {
    let resources = data
        .get("resource")
        .and_then(Value::as_array)
        .ok_or_else(|| "No resources found in index file".to_string())?;

    let mut parsed = Vec::with_capacity(resources.len());
    for item in resources {
        if let Some(dest) = item.get("dest").and_then(Value::as_str) {
            if !safe_dest(dest) {
                return Err(format!("Unsafe destination path in index file: {dest}"));
            }
            parsed.push(ResourceItem {
                dest: dest.to_string(),
                remote_path: None,
                checksum: item
                    .get("md5")
                    .and_then(Value::as_str)
                    .map(|md5| Checksum::Md5(md5.to_string())),
                size: item.get("size").and_then(Value::as_u64),
            });
        }
    }

    Ok(parsed)
}

pub fn unique_resources(resources: Vec<ResourceItem>) -> Result<Vec<ResourceItem>, String> {
    let mut seen = HashMap::new();
    let mut unique = Vec::with_capacity(resources.len());
    for item in resources {
        let path = item.dest.replace('\\', "/").to_lowercase();
        let checksum = item
            .checksum
            .as_ref()
            .map(|checksum| checksum.expected().to_ascii_lowercase());
        let content = (checksum, item.size);
        match seen.entry(path.trim_start_matches('/').to_string()) {
            Entry::Vacant(entry) => {
                entry.insert(content);
                unique.push(item);
            }
            Entry::Occupied(entry) if *entry.get() == content => {}
            Entry::Occupied(_) => {
                return Err(format!(
                    "Conflicting entries for the same file: {}",
                    item.dest
                ));
            }
        }
    }
    Ok(unique)
}

pub fn ask_concurrency() -> Result<DownloadOptions, io::Error> {
    let defaults = DownloadOptions::default();
    let download_concurrency =
        prompt_concurrency("concurrent downloads", defaults.download_concurrency)?;
    let verify_concurrency =
        prompt_concurrency("concurrent verifications", defaults.verify_concurrency)?;

    Ok(DownloadOptions {
        download_concurrency,
        verify_concurrency,
    })
}

fn worker_count_limit(default_value: usize) -> usize {
    let computed = std::thread::available_parallelism()
        .map(|parallelism| parallelism.get().saturating_mul(4))
        .unwrap_or(32)
        .min(64);
    computed.max(default_value)
}

fn clamp_worker_count(value: usize, default_value: usize) -> usize {
    value.min(worker_count_limit(default_value))
}

fn prompt_concurrency(label: &str, default_value: usize) -> Result<usize, io::Error> {
    print!(
        "{} Enter {} [default {}]: ",
        Status::question(),
        label,
        default_value
    );
    io::stdout().flush().unwrap();

    let input = read_line()?;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(default_value);
    }

    if let Ok(parsed) = trimmed.parse::<usize>()
        && parsed > 0
    {
        let limit = worker_count_limit(default_value);
        if parsed > limit {
            println!(
                "{} Value too large, clamping {} to {}",
                Status::warning(),
                label,
                limit
            );
            return Ok(clamp_worker_count(parsed, default_value));
        }

        return Ok(parsed);
    }

    println!(
        "{} Invalid value, using default {} for {}",
        Status::warning(),
        default_value,
        label
    );
    Ok(default_value)
}

pub fn read_line() -> Result<String, io::Error> {
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(input)
}

pub fn ask_choice(question: &str, count: usize) -> Result<usize, String> {
    let choices = choice_list(count);
    loop {
        print!("{} {} ({}): ", Status::question(), question, choices);
        io::stdout()
            .flush()
            .map_err(|e| format!("Failed to flush stdout: {}", e))?;

        let input = read_line().map_err(|e| format!("Failed to read input: {}", e))?;
        if input.is_empty() {
            return Err(format!("Input closed at \"{}\"", question));
        }
        if input.trim().is_empty() {
            continue;
        }

        match parse_choice(&input, count) {
            Some(index) => return Ok(index),
            None => println!(
                "{} Invalid choice, please enter {}",
                Status::error(),
                choices
            ),
        }
    }
}

fn choice_list(count: usize) -> String {
    let numbers: Vec<String> = (1..=count).map(|n| n.to_string()).collect();
    match numbers.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} or {}", rest.join(", "), last),
    }
}

fn parse_choice(input: &str, count: usize) -> Option<usize> {
    input
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|n| (1..=count).contains(n))
        .map(|n| n - 1)
}

pub fn read_line_interruptible(should_stop: &AtomicBool) -> Result<String, io::Error> {
    if should_stop.load(Ordering::SeqCst) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Input interrupted",
        ));
    }

    let mut input = String::new();
    match io::stdin().read_line(&mut input) {
        Ok(_) => {
            if should_stop.load(Ordering::SeqCst) {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Input interrupted",
                ))
            } else {
                Ok(input)
            }
        }
        Err(err)
            if err.kind() == io::ErrorKind::Interrupted || should_stop.load(Ordering::SeqCst) =>
        {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Input interrupted",
            ))
        }
        Err(err) => Err(err),
    }
}

pub fn get_version(data: &Value, category: &str, version: &str) -> Result<String, String> {
    data[category][version]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Missing {} URL", version))
}

pub fn exit_with_error(log_file: &SharedLogFile, error: &str) -> ! {
    log_error(log_file, error);

    clear_screen();

    println!("{} {}", Status::error(), error);
    println!("\n{} Press Enter to exit...", Status::warning());
    let _ = io::stdin().read_line(&mut String::new());
    std::process::exit(1);
}

pub fn clear_screen() {
    #[cfg(windows)]
    {
        let _ = clear();
    }

    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("clear").status();
    }
}

pub fn setup_ctrlc(should_stop: Arc<std::sync::atomic::AtomicBool>) {
    let interrupt_count = Arc::new(AtomicUsize::new(0));

    ctrlc::set_handler(move || {
        let count = interrupt_count.fetch_add(1, Ordering::SeqCst) + 1;
        should_stop.store(true, Ordering::SeqCst);

        if count >= 2 {
            eprintln!("\n{} Force exiting after second Ctrl-C", Status::warning());
            std::process::exit(130);
        }
    })
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::{
        choice_list, clamp_worker_count, parse_choice, parse_resources, worker_count_limit,
    };
    use serde_json::json;

    #[test]
    fn index_with_unsafe_path_is_rejected() {
        let index = |dest: &str| json!({ "resource": [{ "dest": "ok" }, { "dest": dest }] });
        assert_eq!(parse_resources(&index("/Client/a.pak")).unwrap().len(), 2);
        assert!(parse_resources(&index("../a")).is_err());
    }

    #[test]
    fn choice_list_formats_like_existing_prompts() {
        assert_eq!(choice_list(1), "1");
        assert_eq!(choice_list(2), "1 or 2");
        assert_eq!(choice_list(3), "1, 2 or 3");
    }

    #[test]
    fn parse_choice_is_one_based_and_bounded() {
        assert_eq!(parse_choice(" 1\n", 2), Some(0));
        assert_eq!(parse_choice("2", 2), Some(1));
        assert_eq!(parse_choice("0", 2), None);
        assert_eq!(parse_choice("3", 2), None);
        assert_eq!(parse_choice("x", 2), None);
    }

    #[test]
    fn clamp_worker_count_limits_large_values() {
        let default_value = 4;
        let limit = worker_count_limit(default_value);

        assert_eq!(clamp_worker_count(usize::MAX, default_value), limit);
    }

    #[test]
    fn worker_count_limit_never_drops_below_default() {
        assert!(worker_count_limit(8) >= 8);
    }
}
