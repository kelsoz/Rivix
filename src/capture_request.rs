//! A one-bit, current-user request mailbox. It carries no arguments or file paths.
use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

const TTL: Duration = Duration::from_secs(10);

pub fn is_invocation(mut args: impl Iterator<Item = OsString>) -> bool {
    args.next().is_some_and(|arg| arg == "--capture-ui") && args.next().is_none()
}

pub fn request_path() -> io::Result<PathBuf> {
    let root = std::env::var_os("LOCALAPPDATA")
        .filter(|root| Path::new(root).is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "no per-user LOCALAPPDATA directory",
            )
        })?;
    Ok(Path::new(&root).join("Rivix").join("capture-ui.request"))
}

pub fn publish() -> io::Result<()> {
    let marker = request_path()?;
    fs::create_dir_all(marker.parent().expect("request has parent"))?;
    publish_at(&marker)
}

fn publish_at(marker: &Path) -> io::Result<()> {
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(marker)
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

fn fresh(now: SystemTime, written: SystemTime) -> bool {
    now.duration_since(written).is_ok_and(|age| age <= TTL)
}

pub fn take(marker: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(marker) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    // Do not resolve symlinks or open any content from the mailbox.
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Ok(false);
    }
    let accepted = metadata
        .modified()
        .is_ok_and(|written| fresh(SystemTime::now(), written));
    fs::remove_file(marker)?;
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_bare_capture_flag() {
        assert!(is_invocation([OsString::from("--capture-ui")].into_iter()));
        assert!(!is_invocation(
            ["--capture-ui", "--full"].map(OsString::from).into_iter()
        ));
        assert!(!is_invocation([OsString::from("--help")].into_iter()));
    }

    #[test]
    fn old_and_future_requests_do_not_trigger() {
        let now = SystemTime::now();
        assert!(fresh(now, now));
        assert!(!fresh(now, now - TTL - Duration::from_secs(1)));
        assert!(!fresh(now, now + Duration::from_secs(1)));
    }

    #[test]
    fn repeated_requests_coalesce_and_mailbox_reopens() -> io::Result<()> {
        let Some(temp) = std::env::var_os("RIVIX_TEST_TEMP") else {
            // The timing/command tests remain useful without a designated scratch folder.
            eprintln!("Set RIVIX_TEST_TEMP to run mailbox file-I/O test");
            return Ok(());
        };
        let marker =
            PathBuf::from(temp).join(format!("capture-ui-test-{}.request", std::process::id()));
        assert!(!take(&marker)?);
        publish_at(&marker)?;
        publish_at(&marker)?;
        assert!(take(&marker)?);
        assert!(!take(&marker)?);
        publish_at(&marker)?;
        assert!(take(&marker)?);
        Ok(())
    }
}
