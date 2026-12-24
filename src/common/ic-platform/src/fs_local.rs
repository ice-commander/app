use std::fs::File;
use std::path::{Path, PathBuf};
use tokio::io::AsyncReadExt;

pub fn sanitize_windows_path(path: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let p_str = path.to_string_lossy();
        if p_str.starts_with('/') && p_str.len() >= 3 && p_str.chars().nth(2) == Some(':') {
            return PathBuf::from(&p_str[1..]);
        }
    }
    path.to_path_buf()
}

pub type DirWithDate = (String, String);
pub type FileWithDate = (String, u64, String);
pub type DirectoryListing = (Vec<DirWithDate>, Vec<FileWithDate>);

pub fn list_local_directory(target_dir: &Path) -> std::io::Result<DirectoryListing> {
    let mut directories = Vec::new();
    let mut files = Vec::new();

    #[cfg(target_os = "windows")]
    {
        extern "system" {
            fn GetLogicalDrives() -> u32;
        }

        let p_str = target_dir.to_string_lossy();
        if p_str == "/" {
            let mask = unsafe { GetLogicalDrives() };
            for b in 0..26 {
                if (mask & (1 << b)) != 0 {
                    let drive = format!("{}:\\", (b'A' + b) as char);
                    directories.push((drive, "".to_string()));
                }
            }
            return Ok((directories, files));
        }
    }

    let safe_target = sanitize_windows_path(target_dir);

    for entry_result in std::fs::read_dir(&safe_target)?.flatten() {
        if let Ok(file_type) = entry_result.file_type() {
            let name = entry_result.file_name().to_string_lossy().to_string();
            let date_str = entry_result
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| {
                    let datetime: chrono::DateTime<chrono::Local> = t.into();
                    datetime.format("%Y-%m-%d %H:%M:%S").to_string()
                })
                .unwrap_or_default();
            if file_type.is_dir() {
                directories.push((name, date_str));
            } else {
                let size = entry_result.metadata().map(|m| m.len()).unwrap_or(0);
                files.push((name, size, date_str));
            }
        }
    }
    Ok((directories, files))
}

fn refuse_all_but_files(meta: std::fs::Metadata) -> std::io::Result<()> {
    if meta.is_dir() {
        return Err(std::io::ErrorKind::IsADirectory.into());
    }
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(())
}

pub fn open_file(path: &Path) -> std::io::Result<File> {
    refuse_all_but_files(std::fs::metadata(path)?)?;
    File::open(path)
}

pub fn create_file(path: &Path) -> std::io::Result<File> {
    if let Ok(there) = std::fs::metadata(path) {
        refuse_all_but_files(there)?;
    }
    File::create(path)
}

#[cfg(unix)]
pub fn close_file(file: File) -> std::io::Result<()> {
    use std::os::fd::IntoRawFd;
    use std::os::raw::c_int;

    extern "C" {
        fn close(fd: c_int) -> c_int;
    }
    // SAFETY: the descriptor has just been given up by its only owner.
    if unsafe { close(file.into_raw_fd()) } == 0 {
        return Ok(());
    }
    match std::io::Error::last_os_error() {
        why if why.kind() == std::io::ErrorKind::Interrupted => Ok(()),
        why => Err(why),
    }
}

#[cfg(not(unix))]
pub fn close_file(file: File) -> std::io::Result<()> {
    drop(file);
    Ok(())
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: Option<u32>) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = mode {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
}

#[cfg(not(unix))]
pub fn set_mode(_path: &Path, _mode: Option<u32>) {}

pub async fn rename_local_entry(target_entry: &Path, new_entry: &Path) -> Result<(), String> {
    let safe_target = sanitize_windows_path(target_entry);
    let safe_new = sanitize_windows_path(new_entry);

    if let Some(parent) = safe_new.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    tokio::fs::rename(&safe_target, &safe_new)
        .await
        .map_err(|e| e.to_string())
}

pub async fn write_local_file_chunk(
    target_path: &Path,
    offset: u64,
    data: &[u8],
) -> Result<(), String> {
    use tokio::io::{AsyncSeekExt, AsyncWriteExt};
    let safe_target = sanitize_windows_path(target_path);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&safe_target)
        .await
        .map_err(|e| e.to_string())?;

    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| e.to_string())?;

    file.write_all(data).await.map_err(|e| e.to_string())?;
    file.flush().await.map_err(|e| e.to_string())
}

pub async fn read_local_file_chunk(
    target_path: &Path,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncSeekExt;
    let safe_target = sanitize_windows_path(target_path);
    let mut file = tokio::fs::File::open(&safe_target)
        .await
        .map_err(|e| e.to_string())?;

    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| e.to_string())?;

    let mut buf = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let n = file
            .read(&mut buf[filled..])
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

pub async fn set_local_file_length(target_path: &Path, len: u64) -> Result<(), String> {
    let safe_target = sanitize_windows_path(target_path);
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&safe_target)
        .await
        .map_err(|e| e.to_string())?;
    file.set_len(len).await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn sanitize_non_windows_path_is_identity() {
        #[cfg(not(target_os = "windows"))]
        {
            let p = Path::new("/home/user/docs");
            assert_eq!(sanitize_windows_path(p), PathBuf::from("/home/user/docs"));
        }
    }

    #[cfg(target_os = "windows")]
    mod sanitize_windows {
        use super::*;

        #[test]
        fn strips_leading_slash_before_drive() {
            let p = Path::new("/C:\\Users\\foo");
            assert_eq!(sanitize_windows_path(p), PathBuf::from("C:\\Users\\foo"));
        }

        #[test]
        fn normal_windows_path_unchanged() {
            let p = Path::new("C:\\Users\\foo");
            assert_eq!(sanitize_windows_path(p), PathBuf::from("C:\\Users\\foo"));
        }
    }

    #[test]
    fn list_empty_dir_returns_empty() {
        let dir = tempdir().unwrap();
        let (dirs, files) = list_local_directory(dir.path()).unwrap();
        assert!(dirs.is_empty());
        assert!(files.is_empty());
    }

    #[test]
    fn list_dir_separates_dirs_and_files() {
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("subdir")).unwrap();
        fs::write(dir.path().join("file.txt"), b"hello").unwrap();

        let (dirs, files) = list_local_directory(dir.path()).unwrap();
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].0, "subdir");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "file.txt");
        assert_eq!(files[0].1, 5);
    }

    #[test]
    fn list_nonexistent_dir_reports_the_error() {
        let failed = list_local_directory(Path::new("/this/does/not/exist/xyz123"));
        assert_eq!(
            failed.unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
            "a directory that cannot be read must not pass for an empty one"
        );
    }

    #[tokio::test]
    async fn rename_file_succeeds() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("old.txt");
        let dst = dir.path().join("new.txt");
        fs::write(&src, b"data").unwrap();

        assert!(rename_local_entry(&src, &dst).await.is_ok());
        assert!(!src.exists());
        assert!(dst.exists());
    }

    #[tokio::test]
    async fn rename_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("file.txt");
        let dst = dir.path().join("nested/deep/file.txt");
        fs::write(&src, b"data").unwrap();

        assert!(rename_local_entry(&src, &dst).await.is_ok());
        assert!(dst.exists());
    }

    #[tokio::test]
    async fn write_chunk_at_offset_zero() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("chunk.bin");

        assert!(write_local_file_chunk(&path, 0, b"hello").await.is_ok());
        let content = tokio::fs::read(&path).await.unwrap();
        assert_eq!(content, b"hello");
    }

    #[tokio::test]
    async fn write_chunk_at_nonzero_offset() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("chunk.bin");
        tokio::fs::write(&path, b"0000000000").await.unwrap();

        assert!(write_local_file_chunk(&path, 5, b"world").await.is_ok());
        let content = tokio::fs::read(&path).await.unwrap();
        assert_eq!(&content[5..10], b"world");
    }

    #[tokio::test]
    async fn write_chunk_then_read_chunk_roundtrip() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("blob.bin");
        write_local_file_chunk(&file, 0, b"hello world")
            .await
            .unwrap();
        let got = read_local_file_chunk(&file, 6, 5).await.unwrap();
        assert_eq!(got, b"world".to_vec());
    }

    #[tokio::test]
    async fn write_chunk_at_offset_leaves_a_hole_and_extends() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("sparse.bin");
        write_local_file_chunk(&file, 8, b"tail").await.unwrap();
        assert_eq!(fs::metadata(&file).unwrap().len(), 12);
        let got = read_local_file_chunk(&file, 0, 12).await.unwrap();
        assert_eq!(&got[..8], &[0u8; 8]);
        assert_eq!(&got[8..], b"tail");
    }

    #[tokio::test]
    async fn write_chunk_does_not_truncate_existing_tail() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("keep.bin");
        write_local_file_chunk(&file, 0, b"aaaaaaaa").await.unwrap();
        write_local_file_chunk(&file, 2, b"bb").await.unwrap();
        let got = read_local_file_chunk(&file, 0, 8).await.unwrap();
        assert_eq!(got, b"aabbaaaa".to_vec());
    }

    #[tokio::test]
    async fn read_chunk_past_end_returns_short_buffer() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("short.bin");
        write_local_file_chunk(&file, 0, b"abc").await.unwrap();
        let got = read_local_file_chunk(&file, 1, 64).await.unwrap();
        assert_eq!(got, b"bc".to_vec());
        let empty = read_local_file_chunk(&file, 3, 8).await.unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn read_chunk_missing_file_is_an_error() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("nope.bin");
        assert!(read_local_file_chunk(&file, 0, 4).await.is_err());
    }

    #[tokio::test]
    async fn set_length_creates_grows_and_shrinks() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("len.bin");
        set_local_file_length(&file, 1024).await.unwrap();
        assert_eq!(fs::metadata(&file).unwrap().len(), 1024);
        write_local_file_chunk(&file, 0, b"xyz").await.unwrap();
        set_local_file_length(&file, 2).await.unwrap();
        assert_eq!(fs::metadata(&file).unwrap().len(), 2);
        let got = read_local_file_chunk(&file, 0, 8).await.unwrap();
        assert_eq!(got, b"xy".to_vec());
    }
}
