use md5::{Digest, Md5};
use sha1::Sha1;
use std::{
    fs,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::config::cfg::Checksum;
use crate::config::status::Status;
use crate::io::util::read_line;

#[derive(Debug)]
pub enum VerificationError {
    Interrupted,
    Io(io::Error),
}

const PART_TAG_LEN: usize = 8;
const CHECKSUM_CANCELLATION_ERROR: &str = "Checksum calculation cancelled";

fn calculate_md5_sync(path: &Path) -> io::Result<String> {
    calculate_md5_sync_interruptible(path, None)
}

fn calculate_md5_sync_interruptible(
    path: &Path,
    should_stop: Option<Arc<AtomicBool>>,
) -> io::Result<String> {
    calculate_hash_sync::<Md5>(path, should_stop)
}

fn calculate_hash_sync<D: Digest + Default>(
    path: &Path,
    should_stop: Option<Arc<AtomicBool>>,
) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let mut reader = BufReader::with_capacity(262_144, file);
    let mut hasher = D::default();
    let mut buffer = [0_u8; 262_144];

    loop {
        if let Some(should_stop) = &should_stop
            && should_stop.load(Ordering::SeqCst)
        {
            return Err(io::Error::other(CHECKSUM_CANCELLATION_ERROR));
        }

        let read = match reader.read(&mut buffer) {
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }

    let digest = hasher.finalize();
    let mut result = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        write!(&mut result, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Ok(result)
}

pub async fn verify_checksum_interruptible(
    path: &Path,
    checksum: &Checksum,
    should_stop: Arc<AtomicBool>,
) -> Result<bool, VerificationError> {
    let path = path.to_path_buf();
    let checksum = checksum.clone();
    tokio::task::spawn_blocking(move || {
        let actual = match &checksum {
            Checksum::Md5(_) => calculate_hash_sync::<Md5>(&path, Some(should_stop)),
            Checksum::Sha1(_) => calculate_hash_sync::<Sha1>(&path, Some(should_stop)),
        };
        actual.map(|actual| actual.eq_ignore_ascii_case(checksum.expected()))
    })
    .await
    .map_err(|e| VerificationError::Io(io::Error::other(format!("Checksum task failed: {e}"))))?
    .map_err(|e| {
        if e.to_string() == CHECKSUM_CANCELLATION_ERROR {
            VerificationError::Interrupted
        } else {
            VerificationError::Io(e)
        }
    })
}

pub async fn calculate_md5(path: &Path) -> Result<String, String> {
    let path_buf = path.to_path_buf();
    tokio::task::spawn_blocking(move || calculate_md5_sync(&path_buf))
        .await
        .map_err(|e| format!("Failed to join MD5 task: {}", e))?
        .map_err(|e| format!("Failed to calculate MD5: {}", e))
}

pub async fn calculate_md5_interruptible(
    path: &Path,
    should_stop: Arc<AtomicBool>,
) -> Result<String, VerificationError> {
    let path_buf = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        calculate_md5_sync_interruptible(&path_buf, Some(should_stop))
    })
    .await
    .map_err(|e| {
        VerificationError::Io(io::Error::other(format!("Failed to join MD5 task: {}", e)))
    })?
    .map_err(|e| match e.kind() {
        io::ErrorKind::Other if e.to_string() == CHECKSUM_CANCELLATION_ERROR => {
            VerificationError::Interrupted
        }
        _ => VerificationError::Io(io::Error::new(
            e.kind(),
            format!("Failed to calculate MD5: {}", e),
        )),
    })
}

pub async fn check_existing_file(
    path: &Path,
    expected_md5: Option<&str>,
    expected_size: Option<u64>,
) -> bool {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(_) => return true,
    };

    if let Some(size) = expected_size
        && metadata.len() != size
    {
        if metadata.len() > size {
            let _ = tokio::fs::remove_file(path).await;
        }
        return true;
    }

    if let Some(md5) = expected_md5 {
        match calculate_md5(path).await {
            Ok(actual_md5) if actual_md5 == md5 => {}
            _ => {
                let _ = tokio::fs::remove_file(path).await;
                return true;
            }
        }
    }

    false
}

pub async fn check_existing_file_interruptible(
    path: &Path,
    expected_md5: Option<&str>,
    expected_size: Option<u64>,
    should_stop: Arc<AtomicBool>,
) -> Result<bool, VerificationError> {
    let checksum = expected_md5.map(|value| Checksum::Md5(value.to_string()));
    check_existing_resource_interruptible(path, checksum.as_ref(), expected_size, should_stop).await
}

pub async fn check_existing_resource_interruptible(
    path: &Path,
    checksum: Option<&Checksum>,
    expected_size: Option<u64>,
    should_stop: Arc<AtomicBool>,
) -> Result<bool, VerificationError> {
    let metadata = match tokio::fs::metadata(path).await {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(VerificationError::Io(err)),
    };

    if let Some(size) = expected_size
        && metadata.len() != size
    {
        return Ok(true);
    }

    match checksum {
        Some(checksum) => Ok(!verify_checksum_interruptible(path, checksum, should_stop).await?),
        None => Ok(false),
    }
}

pub async fn file_size(path: &Path) -> u64 {
    tokio::fs::metadata(path)
        .await
        .map(|meta| meta.len())
        .unwrap_or(0)
}

/// Manifest paths are relative to the game root, even when prefixed with a slash.
pub fn resource_local_path(folder: &Path, dest: &str) -> PathBuf {
    let normalized = dest.replace('\\', "/");
    folder.join(normalized.trim_start_matches('/'))
}

/// Rejects paths that would leave the game folder
pub fn safe_dest(dest: &str) -> bool {
    let dest = dest.replace('\\', "/");
    !dest.is_empty()
        && !dest.contains(':')
        && dest
            .trim_start_matches('/')
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Resume only if checksum is equal between part file and remote
pub fn part_path(path: &Path, checksum: Option<&Checksum>) -> PathBuf {
    let tag: String = checksum
        .map(Checksum::expected)
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(PART_TAG_LEN)
        .collect::<String>()
        .to_ascii_lowercase();
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    if !tag.is_empty() {
        name.push(format!(".{tag}"));
    }
    name.push(".part");
    path.with_file_name(name)
}

fn is_part_of(candidate: &str, filename: &str) -> bool {
    let Some(middle) = candidate
        .strip_prefix(filename)
        .and_then(|rest| rest.strip_suffix(".part"))
    else {
        return false;
    };
    middle.is_empty()
        || middle.strip_prefix('.').is_some_and(|tag| {
            tag.len() == PART_TAG_LEN && tag.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

pub async fn install_part(part: &Path, path: &Path) -> io::Result<()> {
    let part = part.to_path_buf();
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        fs::rename(&part, &path)?;
        if let (Some(folder), Some(filename)) =
            (path.parent(), path.file_name().and_then(|n| n.to_str()))
            && let Ok(entries) = fs::read_dir(folder)
        {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| is_part_of(name, filename))
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    })
    .await
    .map_err(io::Error::other)?
}

pub fn get_filename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_string()
}

pub fn get_dir() -> Result<PathBuf, io::Error> {
    loop {
        print!(
            "{} Please specify the directory where the game should be downloaded (press Enter to use the current directory): ",
            Status::question()
        );
        io::stdout().flush()?;

        let input = read_line()?;
        if input.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Input closed before directory selection",
            ));
        }
        let path = input.trim();

        let path = if path.is_empty() {
            std::env::current_dir()?
        } else {
            PathBuf::from(shellexpand::tilde(path).into_owned())
        };

        if path.is_dir() {
            return Ok(path);
        }

        print!(
            "{} Directory does not exist. Create? (y/n): ",
            Status::warning()
        );
        io::stdout().flush()?;

        let input = read_line()?;

        if input.trim().eq_ignore_ascii_case("y") {
            fs::create_dir_all(&path)?;
            return Ok(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{VerificationError, check_existing_file_interruptible, safe_dest};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn resource_paths_stay_relative_to_download_folder() {
        let folder = PathBuf::from("downloads/game");
        for dest in [
            "Client/Content/file.pak",
            "/Client/Content/file.pak",
            "\\Client\\Content\\file.pak",
            "//Client/Content/file.pak",
        ] {
            assert_eq!(
                super::resource_local_path(&folder, dest),
                folder.join("Client/Content/file.pak")
            );
        }
        assert_eq!(
            super::resource_local_path(&folder, "/ClearThirdParty.exe"),
            folder.join("ClearThirdParty.exe")
        );
    }

    #[test]
    fn unsafe_destinations_are_rejected() {
        for dest in ["../a", "a/../../b", "C:/a", "..\\a", "", "/", "a//b"] {
            assert!(!safe_dest(dest), "{dest}");
        }
        for dest in ["/Client/a.pak", "Client\\a.pak", "a..b"] {
            assert!(safe_dest(dest), "{dest}");
        }
    }

    fn unique_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("wuwa-downloader-{name}-{nanos}"))
    }

    #[tokio::test]
    async fn sha1_verification_accepts_uppercase_and_rejects_same_size_corruption() {
        let path = unique_path("sha1");
        fs::write(&path, b"abc").unwrap();
        let checksum =
            crate::config::cfg::Checksum::Sha1("A9993E364706816ABA3E25717850C26C9CD0D89D".into());
        let stop = Arc::new(AtomicBool::new(false));
        assert!(
            !super::check_existing_resource_interruptible(
                &path,
                Some(&checksum),
                Some(3),
                stop.clone(),
            )
            .await
            .unwrap()
        );
        fs::write(&path, b"xyz").unwrap();
        assert!(
            super::check_existing_resource_interruptible(&path, Some(&checksum), Some(3), stop,)
                .await
                .unwrap()
        );
        assert!(path.exists());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn check_existing_file_interruptible_returns_true_for_missing_file() {
        let path = unique_path("missing");

        let result = check_existing_file_interruptible(
            &path,
            None,
            Some(4),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert!(result);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn check_existing_file_interruptible_returns_true_and_keeps_undersized_file() {
        let path = unique_path("size-mismatch");
        fs::write(&path, b"abc").unwrap();

        let result = check_existing_file_interruptible(
            &path,
            None,
            Some(4),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert!(result);
        assert!(path.exists());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn check_existing_file_interruptible_returns_true_and_keeps_oversized_file() {
        let path = unique_path("oversized");
        fs::write(&path, b"abcd").unwrap();

        let result = check_existing_file_interruptible(
            &path,
            None,
            Some(3),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert!(result);
        assert!(path.exists());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn check_existing_file_interruptible_returns_true_and_keeps_file_on_checksum_mismatch() {
        let path = unique_path("checksum-mismatch");
        fs::write(&path, b"abc").unwrap();

        let result = check_existing_file_interruptible(
            &path,
            Some("deadbeef"),
            Some(3),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert!(result);
        assert!(path.exists());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn check_existing_file_interruptible_returns_false_for_valid_file() {
        let path = unique_path("valid");
        fs::write(&path, b"abc").unwrap();

        let result = check_existing_file_interruptible(
            &path,
            Some("900150983cd24fb0d6963f7d28e17f72"),
            Some(3),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();

        assert!(!result);
        assert!(path.exists());
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn check_existing_file_interruptible_propagates_interruptions() {
        let path = unique_path("interrupted");
        fs::write(&path, b"abc").unwrap();

        let result = check_existing_file_interruptible(
            &path,
            Some("900150983cd24fb0d6963f7d28e17f72"),
            Some(3),
            Arc::new(AtomicBool::new(true)),
        )
        .await;

        assert!(matches!(result, Err(VerificationError::Interrupted)));
        let _ = fs::remove_file(path);
    }

    #[tokio::test]
    async fn check_existing_file_interruptible_propagates_io_failures() {
        let path = unique_path("io-failure");
        fs::create_dir(&path).unwrap();

        let result = check_existing_file_interruptible(
            &path,
            Some("900150983cd24fb0d6963f7d28e17f72"),
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .await;

        assert!(matches!(result, Err(VerificationError::Io(_))));
        let _ = fs::remove_dir(path);
    }
}
