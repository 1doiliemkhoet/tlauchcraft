use super::{
    error::{DedicatedServerError, Result},
    safe_fs::{metadata_is_link_or_reparse, path_is_link_or_reparse},
};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ImportProgress {
    pub stage: String,
    pub entries_processed: usize,
    pub total_entries: usize,
    pub bytes_extracted: u64,
}

const MAX_ENTRIES: usize = 20_000;
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn suffix() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|v| v.as_nanos())
        .unwrap_or(0);
    format!("{now}-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

fn reject_link(path: &Path) -> Result<()> {
    if path_is_link_or_reparse(path)? {
        return Err(DedicatedServerError::UnsafeArchiveEntry(format!(
            "symlink/reparse path: {}",
            path.display()
        )));
    }
    Ok(())
}

const POWERSHELL_EXTRACTOR: &str = r#"
$ErrorActionPreference = 'Stop'
$archivePath = [IO.Path]::GetFullPath($env:TL_SERVER_PACK_ZIP)
$destination = [IO.Path]::GetFullPath($env:TL_SERVER_PACK_DEST)
$rootPrefix = $destination.TrimEnd([IO.Path]::DirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
$maxEntries = 20000
$maxEntry = [int64]1073741824
$maxTotal = [int64]8589934592
$maxRatio = 200
$zip = $null
try {
  Add-Type -AssemblyName System.IO.Compression
  Add-Type -AssemblyName System.IO.Compression.FileSystem
  $zip = [IO.Compression.ZipFile]::OpenRead($archivePath)
  if ($zip.Entries.Count -eq 0 -or $zip.Entries.Count -gt $maxEntries) { throw 'INVALID_SERVER_PACK: entry count outside limits' }
  $seen = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
  [int64]$total = 0
  [int64]$extractedBytes = 0
  [int]$processed = 0
  foreach ($entry in $zip.Entries) {
    $raw = $entry.FullName
    if ([string]::IsNullOrWhiteSpace($raw) -or $raw.Contains('\') -or $raw.StartsWith('/') -or $raw -match '^[A-Za-z]:' -or $raw.Contains([char]0)) {
      throw ('UNSAFE_ARCHIVE_ENTRY: invalid path ' + $raw)
    }
    $isDir = $raw.EndsWith('/')
    $relative = if ($isDir) { $raw.TrimEnd('/') } else { $raw }
    $segments = $relative.Split('/')
    if ($segments.Length -eq 0) { throw ('UNSAFE_ARCHIVE_ENTRY: empty path ' + $raw) }
    foreach ($segment in $segments) {
      if ([string]::IsNullOrEmpty($segment) -or $segment -eq '.' -or $segment -eq '..' -or $segment.EndsWith('.') -or $segment.EndsWith(' ') -or $segment -match '[<>:"|?*]' -or $segment -match '^(?i:CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])(\..*)?$') {
        throw ('UNSAFE_ARCHIVE_ENTRY: unsafe path segment ' + $raw)
      }
    }
    if (-not $seen.Add($relative)) { throw ('UNSAFE_ARCHIVE_ENTRY: duplicate entry ' + $relative) }
    [uint32]$attributes = [uint32]([int64]$entry.ExternalAttributes -band 0xFFFFFFFFL)
    $unixType = ($attributes -shr 16) -band 0xF000
    if ($unixType -eq 0xA000 -or (($attributes -band 0x400) -ne 0)) {
      throw ('UNSAFE_ARCHIVE_ENTRY: symlink/reparse entry ' + $raw)
    }
    if (-not $isDir) {
      if ($entry.Length -gt $maxEntry) { throw ('INVALID_SERVER_PACK: entry exceeds size limit ' + $raw) }
      if ($entry.Length -gt 0 -and $entry.CompressedLength -eq 0) { throw ('INVALID_SERVER_PACK: invalid compressed size ' + $raw) }
      if ($entry.CompressedLength -gt 0 -and $entry.Length -gt ($entry.CompressedLength * $maxRatio)) {
        throw ('INVALID_SERVER_PACK: compression ratio exceeds limit ' + $raw)
      }
      $total += $entry.Length
      if ($total -gt $maxTotal) { throw 'INVALID_SERVER_PACK: expanded archive exceeds total size limit' }
    }
    $target = [IO.Path]::GetFullPath([IO.Path]::Combine($destination, ($relative.Replace('/', [IO.Path]::DirectorySeparatorChar))))
    if (-not $target.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
      throw ('UNSAFE_ARCHIVE_ENTRY: destination escaped staging ' + $raw)
    }
    if ($isDir) {
      [IO.Directory]::CreateDirectory($target) | Out-Null
    } else {
      $parent = [IO.Path]::GetDirectoryName($target)
      [IO.Directory]::CreateDirectory($parent) | Out-Null
      $entryStream = $entry.Open()
      try {
        $output = [IO.File]::Open($target, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        try {
          [byte[]]$buffer = New-Object byte[] 65536
          [int64]$written = 0
          while (($read = $entryStream.Read($buffer, 0, $buffer.Length)) -gt 0) {
            $written += $read
            if ($written -gt $entry.Length -or $written -gt $maxEntry) { throw ('INVALID_SERVER_PACK: expanded entry exceeded declared size ' + $raw) }
            $output.Write($buffer, 0, $read)
            $extractedBytes += $read
          }
          if ($written -ne $entry.Length) { throw ('INVALID_SERVER_PACK: entry length mismatch ' + $raw) }
          $output.Flush($true)
        } finally { $output.Dispose() }
      } finally { $entryStream.Dispose() }
      $attributesAfter = [IO.File]::GetAttributes($target)
      if (($attributesAfter -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw ('UNSAFE_ARCHIVE_ENTRY: extracted reparse point ' + $raw)
      }
    }
    $processed++
    [Console]::Out.WriteLine("TL_IMPORT_PROGRESS`t$processed`t$($zip.Entries.Count)`t$extractedBytes")
  }
  if ($seen.Count -eq 0) { throw 'INVALID_SERVER_PACK: archive contains no entries' }
} catch {
  [Console]::Error.WriteLine($_.Exception.Message)
  exit 23
} finally {
  if ($null -ne $zip) { $zip.Dispose() }
}
"#;

fn extract_archive<F: Fn(ImportProgress)>(
    archive: &Path,
    destination: &Path,
    on_progress: &F,
) -> Result<()> {
    let shell = if cfg!(windows) {
        "powershell.exe"
    } else {
        "pwsh"
    };
    let mut child = Command::new(shell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            POWERSHELL_EXTRACTOR,
        ])
        .env("TL_SERVER_PACK_ZIP", archive)
        .env("TL_SERVER_PACK_DEST", destination)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            DedicatedServerError::InvalidServerPack(format!(
                "cannot start safe ZIP extractor: {error}"
            ))
        })?;
    let stderr = child.stderr.take().ok_or_else(|| {
        DedicatedServerError::InvalidServerPack("ZIP extractor stderr unavailable".into())
    })?;
    let stderr_reader = thread::spawn(move || {
        let mut output = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut output);
        output
    });
    let stdout = child.stdout.take().ok_or_else(|| {
        DedicatedServerError::InvalidServerPack("ZIP extractor stdout unavailable".into())
    })?;
    let mut stdout_text = String::new();
    for line in BufReader::new(stdout).lines() {
        let line =
            line.map_err(|error| DedicatedServerError::InvalidServerPack(error.to_string()))?;
        if let Some(progress) = line.strip_prefix("TL_IMPORT_PROGRESS\t") {
            let values: Vec<_> = progress.split('\t').collect();
            if values.len() == 3 {
                if let (Ok(entries_processed), Ok(total_entries), Ok(bytes_extracted)) =
                    (values[0].parse(), values[1].parse(), values[2].parse())
                {
                    on_progress(ImportProgress {
                        stage: "extracting".into(),
                        entries_processed,
                        total_entries,
                        bytes_extracted,
                    });
                }
            }
        } else if !line.is_empty() {
            stdout_text.push_str(&line);
            stdout_text.push('\n');
        }
    }
    let status = child
        .wait()
        .map_err(|error| DedicatedServerError::InvalidServerPack(error.to_string()))?;
    let stderr_text = stderr_reader.join().unwrap_or_default();
    if !status.success() {
        let message = format!("{stderr_text}{stdout_text}");
        if message.contains("UNSAFE_ARCHIVE_ENTRY:") {
            return Err(DedicatedServerError::UnsafeArchiveEntry(
                message.trim().into(),
            ));
        }
        return Err(DedicatedServerError::InvalidServerPack(
            message.trim().into(),
        ));
    }
    Ok(())
}
fn verify_extracted_tree(root: &Path) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    let mut files = 0usize;
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata_is_link_or_reparse(&metadata) {
                return Err(DedicatedServerError::UnsafeArchiveEntry(format!(
                    "reparse/symlink after extraction: {}",
                    path.display()
                )));
            }
            let ty = metadata.file_type();
            if ty.is_dir() {
                stack.push(entry.path());
            } else if ty.is_file() {
                files += 1;
            } else {
                return Err(DedicatedServerError::UnsafeArchiveEntry(
                    "special filesystem entry in extracted pack".into(),
                ));
            }
            if files > MAX_ENTRIES {
                return Err(DedicatedServerError::InvalidServerPack(
                    "extracted file count exceeds limit".into(),
                ));
            }
        }
    }
    if files == 0 {
        return Err(DedicatedServerError::InvalidServerPack(
            "server pack has no regular files".into(),
        ));
    }
    Ok(())
}

/// Safely imports a ZIP into an isolated dedicated-server instance. Extraction happens
/// in a sibling staging directory; the old server-pack is retained until the staged
/// directory has passed validation and is ready to commit. Any failure rolls back.
pub fn import_server_pack(instance_root: &Path, archive: &Path) -> Result<PathBuf> {
    import_server_pack_with_progress(instance_root, archive, |_| {})
}

pub fn import_server_pack_with_progress<F>(
    instance_root: &Path,
    archive: &Path,
    on_progress: F,
) -> Result<PathBuf>
where
    F: Fn(ImportProgress),
{
    reject_link(instance_root)?;
    let root = fs::canonicalize(instance_root)?;
    if !root.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "instance root is not a directory".into(),
        ));
    }
    reject_link(archive)?;
    let archive = fs::canonicalize(archive)?;
    if !archive.is_file() {
        return Err(DedicatedServerError::InvalidServerPack(
            "archive is not a regular file".into(),
        ));
    }
    let target = root.join("server-pack");
    reject_link(&target)?;
    if target.exists() && !target.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "server-pack target is not a directory".into(),
        ));
    }
    let id = suffix();
    let staging_root = root.join(format!(".server-pack-staging-{id}"));
    let staging_pack = staging_root.join("server-pack");
    let rollback = root.join(format!(".server-pack-rollback-{id}"));
    fs::create_dir(&staging_root)?;
    let result = (|| -> Result<()> {
        fs::create_dir(&staging_pack)?;
        on_progress(ImportProgress {
            stage: "extracting".into(),
            entries_processed: 0,
            total_entries: 0,
            bytes_extracted: 0,
        });
        extract_archive(&archive, &staging_pack, &on_progress)?;
        on_progress(ImportProgress {
            stage: "validating".into(),
            entries_processed: 0,
            total_entries: 0,
            bytes_extracted: 0,
        });
        verify_extracted_tree(&staging_pack)?;
        on_progress(ImportProgress {
            stage: "publishing".into(),
            entries_processed: 0,
            total_entries: 0,
            bytes_extracted: 0,
        });
        if target.exists() {
            fs::rename(&target, &rollback)?;
        }
        if let Err(error) = fs::rename(&staging_pack, &target) {
            if rollback.exists() {
                let _ = fs::rename(&rollback, &target);
            }
            return Err(DedicatedServerError::Io(error.to_string()));
        }
        if rollback.exists() {
            let _ = fs::remove_dir_all(&rollback);
        }
        Ok(())
    })();
    let _ = fs::remove_dir_all(&staging_root);
    if result.is_err() && rollback.exists() && !target.exists() {
        let _ = fs::rename(&rollback, &target);
    }
    result?;
    on_progress(ImportProgress {
        stage: "completed".into(),
        entries_processed: 0,
        total_entries: 0,
        bytes_extracted: 0,
    });
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for byte in bytes {
            crc ^= *byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB88320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    fn zip_one(name: &str, data: &[u8], external_attributes: u32) -> Vec<u8> {
        let name_bytes = name.as_bytes();
        let crc = crc32(data);
        let size = data.len() as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&0x04034b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        let central_offset = out.len() as u32;
        out.extend_from_slice(&0x02014b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&external_attributes.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name_bytes);
        let central_size = out.len() as u32 - central_offset;
        out.extend_from_slice(&0x06054b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&central_size.to_le_bytes());
        out.extend_from_slice(&central_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
    fn duplicate_archive(single: &[u8]) -> Vec<u8> {
        let eocd = single.len() - 22;
        let central_offset =
            u32::from_le_bytes(single[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let central_size =
            u32::from_le_bytes(single[eocd + 12..eocd + 16].try_into().unwrap()) as usize;
        let central = &single[central_offset..central_offset + central_size];
        let mut out = single[..central_offset].to_vec();
        out.extend_from_slice(central);
        out.extend_from_slice(central);
        out.extend_from_slice(&0x06054b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&((central_size * 2) as u32).to_le_bytes());
        out.extend_from_slice(&(central_offset as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
    fn archive_with_entry_count(single: &[u8], count: u16) -> Vec<u8> {
        let eocd = single.len() - 22;
        let central_offset =
            u32::from_le_bytes(single[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let central_size =
            u32::from_le_bytes(single[eocd + 12..eocd + 16].try_into().unwrap()) as usize;
        let central = &single[central_offset..central_offset + central_size];
        let mut out = single[..central_offset].to_vec();
        for _ in 0..count {
            out.extend_from_slice(central);
        }
        out.extend_from_slice(&0x06054b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&((central_size * count as usize) as u32).to_le_bytes());
        out.extend_from_slice(&(central_offset as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
    fn oversized_archive(single: &[u8]) -> Vec<u8> {
        let mut out = single.to_vec();
        let eocd = out.len() - 22;
        let central_offset =
            u32::from_le_bytes(out[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let declared = (1024u32 * 1024 * 1024) + 1;
        out[22..26].copy_from_slice(&declared.to_le_bytes());
        out[central_offset + 24..central_offset + 28].copy_from_slice(&declared.to_le_bytes());
        out
    }
    fn bomb_archive(single: &[u8]) -> Vec<u8> {
        let mut out = single.to_vec();
        let eocd = out.len() - 22;
        let central_offset =
            u32::from_le_bytes(out[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        out[22..26].copy_from_slice(&5000u32.to_le_bytes());
        out[central_offset + 24..central_offset + 28].copy_from_slice(&5000u32.to_le_bytes());
        out
    }
    fn fixture(tmp: &Path, name: &str, attrs: u32) -> PathBuf {
        let path = tmp.join("fixture.zip");
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&zip_one(name, b"server fixture", attrs))
            .unwrap();
        path
    }
    #[test]
    fn imports_valid_archive_and_replaces_only_server_pack() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("server-pack")).unwrap();
        fs::write(tmp.path().join("server-pack/old.txt"), "old").unwrap();
        let zip = fixture(tmp.path(), "mods/test.jar", 0);
        let imported = import_server_pack(tmp.path(), &zip).unwrap();
        assert!(imported.join("mods/test.jar").is_file());
        assert!(!imported.join("old.txt").exists());
    }
    #[test]
    fn zip_slip_and_symlink_are_rejected_without_destroying_old_pack() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("server-pack")).unwrap();
        fs::write(tmp.path().join("server-pack/keep.txt"), "keep").unwrap();
        for (name, attrs) in [("../escape.txt", 0), ("link", 0xA000u32 << 16)] {
            let zip = fixture(tmp.path(), name, attrs);
            let error = import_server_pack(tmp.path(), &zip).unwrap_err();
            assert_eq!(error.code(), "UNSAFE_ARCHIVE_ENTRY");
            assert_eq!(
                fs::read_to_string(tmp.path().join("server-pack/keep.txt")).unwrap(),
                "keep"
            );
        }
    }
    #[test]
    fn duplicate_entry_and_zip_bomb_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("server-pack")).unwrap();
        let single = zip_one("mods/test.jar", b"server fixture", 0);
        let duplicate = tmp.path().join("duplicate.zip");
        fs::write(&duplicate, duplicate_archive(&single)).unwrap();
        assert_eq!(
            import_server_pack(tmp.path(), &duplicate)
                .unwrap_err()
                .code(),
            "UNSAFE_ARCHIVE_ENTRY"
        );
        let bomb = tmp.path().join("bomb.zip");
        fs::write(&bomb, bomb_archive(&single)).unwrap();
        assert_eq!(
            import_server_pack(tmp.path(), &bomb).unwrap_err().code(),
            "INVALID_SERVER_PACK"
        );
    }
    #[test]
    fn entry_count_and_single_entry_size_limits_are_enforced() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("server-pack")).unwrap();
        let single = zip_one("mods/test.jar", b"server fixture", 0);
        let too_many = tmp.path().join("too-many.zip");
        fs::write(&too_many, archive_with_entry_count(&single, 20_001)).unwrap();
        assert_eq!(
            import_server_pack(tmp.path(), &too_many)
                .unwrap_err()
                .code(),
            "INVALID_SERVER_PACK"
        );
        let too_large = tmp.path().join("too-large.zip");
        fs::write(&too_large, oversized_archive(&single)).unwrap();
        assert_eq!(
            import_server_pack(tmp.path(), &too_large)
                .unwrap_err()
                .code(),
            "INVALID_SERVER_PACK"
        );
    }
    #[test]
    fn invalid_zip_has_stable_error_code_and_rolls_back() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("server-pack")).unwrap();
        fs::write(tmp.path().join("server-pack/keep.txt"), "keep").unwrap();
        let bad = tmp.path().join("bad.zip");
        fs::write(&bad, b"not a zip").unwrap();
        let error = import_server_pack(tmp.path(), &bad).unwrap_err();
        assert_eq!(error.code(), "INVALID_SERVER_PACK");
        assert!(tmp.path().join("server-pack/keep.txt").is_file());
    }
    #[test]
    fn import_with_progress_reports_entries_bytes_and_phases() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("server-pack")).unwrap();
        let zip = fixture(tmp.path(), "mods/test.jar", 0);
        let updates = std::cell::RefCell::new(Vec::new());
        import_server_pack_with_progress(tmp.path(), &zip, |progress| {
            updates.borrow_mut().push(progress)
        })
        .unwrap();
        let updates = updates.into_inner();
        assert!(updates.iter().any(|item| item.stage == "extracting"
            && item.entries_processed == 1
            && item.total_entries == 1
            && item.bytes_extracted > 0));
        assert!(updates.iter().any(|item| item.stage == "validating"));
        assert!(updates.iter().any(|item| item.stage == "publishing"));
        assert!(updates.iter().any(|item| item.stage == "completed"));
    }
}
