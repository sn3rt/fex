use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::ops::ProgressReporter;

const SFTP_VERSION: u32 = 3;
const MAX_PACKET_BYTES: usize = 4 * 1024 * 1024;
const IO_CHUNK_BYTES: usize = 64 * 1024;

// SFTP v3 packet types (draft-ietf-secsh-filexfer-02).
const SSH_FXP_INIT: u8 = 1;
const SSH_FXP_VERSION: u8 = 2;
const SSH_FXP_OPEN: u8 = 3;
const SSH_FXP_CLOSE: u8 = 4;
const SSH_FXP_READ: u8 = 5;
const SSH_FXP_WRITE: u8 = 6;
const SSH_FXP_LSTAT: u8 = 7;
const SSH_FXP_OPENDIR: u8 = 11;
const SSH_FXP_READDIR: u8 = 12;
const SSH_FXP_REMOVE: u8 = 13;
const SSH_FXP_MKDIR: u8 = 14;
const SSH_FXP_RMDIR: u8 = 15;
const SSH_FXP_REALPATH: u8 = 16;
const SSH_FXP_STAT: u8 = 17;
const SSH_FXP_RENAME: u8 = 18;
const SSH_FXP_READLINK: u8 = 19;
const SSH_FXP_SYMLINK: u8 = 20;
const SSH_FXP_STATUS: u8 = 101;
const SSH_FXP_HANDLE: u8 = 102;
const SSH_FXP_DATA: u8 = 103;
const SSH_FXP_NAME: u8 = 104;
const SSH_FXP_ATTRS: u8 = 105;

// Status codes.
pub const SSH_FX_OK: u32 = 0;
pub const SSH_FX_EOF: u32 = 1;

// Open flags.
const SSH_FXF_READ: u32 = 0x0000_0001;
const SSH_FXF_WRITE: u32 = 0x0000_0002;
const SSH_FXF_CREAT: u32 = 0x0000_0008;
const SSH_FXF_TRUNC: u32 = 0x0000_0010;
const SSH_FXF_EXCL: u32 = 0x0000_0020;

// Attribute bitmask flags.
const SSH_FILEXFER_ATTR_SIZE: u32 = 0x0000_0001;
const SSH_FILEXFER_ATTR_UIDGID: u32 = 0x0000_0002;
const SSH_FILEXFER_ATTR_PERMISSIONS: u32 = 0x0000_0004;
const SSH_FILEXFER_ATTR_ACMODTIME: u32 = 0x0000_0008;
const SSH_FILEXFER_ATTR_EXTENDED: u32 = 0x8000_0000;

// POSIX file type masks inside `permissions`.
const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SftpAttrs {
    pub size: Option<u64>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub permissions: Option<u32>,
    pub atime: Option<u32>,
    pub mtime: Option<u32>,
}

impl SftpAttrs {
    pub fn is_dir(&self) -> bool {
        self.permissions.is_some_and(|m| (m & S_IFMT) == S_IFDIR)
    }

    pub fn is_symlink(&self) -> bool {
        self.permissions.is_some_and(|m| (m & S_IFMT) == S_IFLNK)
    }

    pub fn modified_time(&self) -> Option<SystemTime> {
        self.mtime
            .map(|secs| UNIX_EPOCH + Duration::from_secs(u64::from(secs)))
    }
}

#[derive(Debug, Clone)]
pub struct RemoteDirEntry {
    pub name: String,
    pub attrs: SftpAttrs,
}

#[derive(Debug, Clone)]
pub struct SftpStatusError {
    pub code: u32,
    pub message: String,
}

impl std::fmt::Display for SftpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "SFTP status {}", status_code_name(self.code))
        } else {
            write!(f, "SFTP {} ({})", self.message, status_code_name(self.code))
        }
    }
}

impl std::error::Error for SftpStatusError {}

fn status_code_name(code: u32) -> &'static str {
    match code {
        0 => "OK",
        1 => "EOF",
        2 => "no such file",
        3 => "permission denied",
        4 => "failure",
        5 => "bad message",
        6 => "no connection",
        7 => "connection lost",
        8 => "unsupported",
        _ => "error",
    }
}

// A READDIR name must be exactly one literal component. Lossy decoding
// could turn two different names into the same local or remote path.
fn directory_name(bytes: Vec<u8>) -> Result<Option<String>> {
    let name = String::from_utf8(bytes).context("invalid UTF-8 in SFTP filename")?;
    if name == "." || name == ".." {
        return Ok(None);
    }
    if name.is_empty() || name.contains(['/', '\0']) {
        bail!("invalid SFTP directory entry");
    }
    Ok(Some(name))
}

fn validate_download_link(target: &str) -> Result<()> {
    use std::path::Component;
    if target.is_empty()
        || Path::new(target)
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        bail!("refusing absolute or parent-relative SFTP symlink");
    }
    Ok(())
}

pub struct SftpClient {
    reader: Pin<Box<dyn AsyncRead + Send>>,
    writer: Pin<Box<dyn AsyncWrite + Send>>,
    next_id: u32,
}

impl SftpClient {
    pub fn new<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Send + 'static,
        W: AsyncWrite + Send + 'static,
    {
        Self {
            reader: Box::pin(reader),
            writer: Box::pin(writer),
            next_id: 1,
        }
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    async fn send_packet(&mut self, pkt_type: u8, body: &[u8]) -> Result<()> {
        let total_len = 1usize
            .checked_add(body.len())
            .ok_or_else(|| anyhow!("SFTP packet length overflow"))?;
        if total_len > MAX_PACKET_BYTES {
            bail!("outgoing SFTP packet exceeds limit ({total_len} bytes)");
        }
        let mut header = [0u8; 5];
        header[0..4].copy_from_slice(&(total_len as u32).to_be_bytes());
        header[4] = pkt_type;
        self.writer.write_all(&header).await?;
        self.writer.write_all(body).await?;
        self.writer.flush().await?;
        Ok(())
    }

    async fn recv_packet(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut len_buf = [0u8; 4];
        self.reader
            .read_exact(&mut len_buf)
            .await
            .context("SFTP connection closed while reading packet length")?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_PACKET_BYTES {
            bail!("invalid SFTP packet length {len}");
        }
        let mut buf = vec![0u8; len];
        self.reader
            .read_exact(&mut buf)
            .await
            .context("SFTP connection closed while reading packet body")?;
        let pkt_type = buf[0];
        let body = buf.split_off(1);
        Ok((pkt_type, body))
    }

    pub async fn init(&mut self) -> Result<u32> {
        let mut body = Vec::with_capacity(4);
        body.extend_from_slice(&SFTP_VERSION.to_be_bytes());
        self.send_packet(SSH_FXP_INIT, &body).await?;

        let (pkt_type, payload) = self.recv_packet().await?;
        if pkt_type != SSH_FXP_VERSION {
            bail!("expected SSH_FXP_VERSION (2), got packet type {pkt_type}");
        }
        let mut cur = PacketReader::new(&payload);
        let server_ver = cur.read_u32()?;
        Ok(server_ver)
    }

    pub async fn realpath(&mut self, path: &str) -> Result<String> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(path);
        self.send_packet(SSH_FXP_REALPATH, &w.buf).await?;

        let (pkt_type, payload) = self.recv_packet().await?;
        let mut cur = PacketReader::new(&payload);
        let resp_id = cur.read_u32()?;
        ensure_id(id, resp_id)?;
        match pkt_type {
            SSH_FXP_NAME => {
                let count = cur.read_u32()?;
                if count == 0 {
                    bail!("SSH_FXP_REALPATH returned 0 entries");
                }
                cur.read_string()
            }
            SSH_FXP_STATUS => Err(parse_status_err(&mut cur)?.into()),
            other => bail!("unexpected SFTP response {other} for REALPATH"),
        }
    }

    pub async fn stat(&mut self, path: &str) -> Result<SftpAttrs> {
        self.stat_inner(SSH_FXP_STAT, path).await
    }

    pub async fn lstat(&mut self, path: &str) -> Result<SftpAttrs> {
        self.stat_inner(SSH_FXP_LSTAT, path).await
    }

    async fn stat_inner(&mut self, op: u8, path: &str) -> Result<SftpAttrs> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(path);
        self.send_packet(op, &w.buf).await?;

        let (pkt_type, payload) = self.recv_packet().await?;
        let mut cur = PacketReader::new(&payload);
        let resp_id = cur.read_u32()?;
        ensure_id(id, resp_id)?;
        match pkt_type {
            SSH_FXP_ATTRS => cur.read_attrs(),
            SSH_FXP_STATUS => Err(parse_status_err(&mut cur)?.into()),
            other => bail!("unexpected SFTP response {other} for STAT"),
        }
    }

    pub async fn readlink(&mut self, path: &str) -> Result<String> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(path);
        self.send_packet(SSH_FXP_READLINK, &w.buf).await?;

        let (pkt_type, payload) = self.recv_packet().await?;
        let mut cur = PacketReader::new(&payload);
        let resp_id = cur.read_u32()?;
        ensure_id(id, resp_id)?;
        match pkt_type {
            SSH_FXP_NAME => {
                let count = cur.read_u32()?;
                if count == 0 {
                    bail!("SSH_FXP_READLINK returned 0 entries");
                }
                cur.read_string()
            }
            SSH_FXP_STATUS => Err(parse_status_err(&mut cur)?.into()),
            other => bail!("unexpected SFTP response {other} for READLINK"),
        }
    }

    pub async fn readdir(&mut self, path: &str) -> Result<Vec<RemoteDirEntry>> {
        let handle = self.opendir(path).await?;
        let mut entries = Vec::new();
        let mut names = std::collections::HashSet::new();
        let read_res = async {
            loop {
                let id = self.alloc_id();
                let mut w = PacketWriter::new(id);
                w.write_bytes(&handle);
                self.send_packet(SSH_FXP_READDIR, &w.buf).await?;

                let (pkt_type, payload) = self.recv_packet().await?;
                let mut cur = PacketReader::new(&payload);
                let resp_id = cur.read_u32()?;
                ensure_id(id, resp_id)?;
                match pkt_type {
                    SSH_FXP_NAME => {
                        let count = cur.read_u32()?;
                        for _ in 0..count {
                            let filename = directory_name(cur.read_bytes()?)?;
                            let _longname = cur.read_bytes()?;
                            let attrs = cur.read_attrs()?;
                            if let Some(filename) = filename {
                                if !names.insert(filename.clone()) {
                                    bail!("duplicate SFTP directory entry");
                                }
                                entries.push(RemoteDirEntry {
                                    name: filename,
                                    attrs,
                                });
                            }
                        }
                    }
                    SSH_FXP_STATUS => {
                        let st = parse_status_err(&mut cur)?;
                        if st.code == SSH_FX_EOF {
                            break;
                        }
                        return Err(st.into());
                    }
                    other => bail!("unexpected SFTP response {other} for READDIR"),
                }
            }
            Ok(())
        }
        .await;

        let close = self.close_handle(&handle).await;
        read_res?;
        close?;
        Ok(entries)
    }

    async fn opendir(&mut self, path: &str) -> Result<Vec<u8>> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(path);
        self.send_packet(SSH_FXP_OPENDIR, &w.buf).await?;

        let (pkt_type, payload) = self.recv_packet().await?;
        let mut cur = PacketReader::new(&payload);
        let resp_id = cur.read_u32()?;
        ensure_id(id, resp_id)?;
        match pkt_type {
            SSH_FXP_HANDLE => cur.read_bytes(),
            SSH_FXP_STATUS => Err(parse_status_err(&mut cur)?.into()),
            other => bail!("unexpected SFTP response {other} for OPENDIR"),
        }
    }

    async fn open_file(&mut self, path: &str, flags: u32) -> Result<Vec<u8>> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(path);
        w.write_u32(flags);
        if flags & SSH_FXF_CREAT != 0 {
            w.write_u32(SSH_FILEXFER_ATTR_PERMISSIONS);
            w.write_u32(0o600);
        } else {
            w.write_u32(0);
        }
        self.send_packet(SSH_FXP_OPEN, &w.buf).await?;

        let (pkt_type, payload) = self.recv_packet().await?;
        let mut cur = PacketReader::new(&payload);
        let resp_id = cur.read_u32()?;
        ensure_id(id, resp_id)?;
        match pkt_type {
            SSH_FXP_HANDLE => cur.read_bytes(),
            SSH_FXP_STATUS => Err(parse_status_err(&mut cur)?.into()),
            other => bail!("unexpected SFTP response {other} for OPEN"),
        }
    }

    async fn close_handle(&mut self, handle: &[u8]) -> Result<()> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_bytes(handle);
        self.send_packet(SSH_FXP_CLOSE, &w.buf).await?;
        self.expect_ok_status(id).await
    }

    async fn read_chunk(
        &mut self,
        handle: &[u8],
        offset: u64,
        len: u32,
    ) -> Result<Option<Vec<u8>>> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_bytes(handle);
        w.write_u64(offset);
        w.write_u32(len);
        self.send_packet(SSH_FXP_READ, &w.buf).await?;

        let (pkt_type, payload) = self.recv_packet().await?;
        let mut cur = PacketReader::new(&payload);
        let resp_id = cur.read_u32()?;
        ensure_id(id, resp_id)?;
        match pkt_type {
            SSH_FXP_DATA => {
                let data = cur.read_bytes()?;
                if data.len() > len as usize {
                    bail!("SFTP server exceeded requested read size");
                }
                Ok(Some(data))
            }
            SSH_FXP_STATUS => {
                let st = parse_status_err(&mut cur)?;
                if st.code == SSH_FX_EOF {
                    Ok(None)
                } else {
                    Err(st.into())
                }
            }
            other => bail!("unexpected SFTP response {other} for READ"),
        }
    }

    async fn write_chunk(&mut self, handle: &[u8], offset: u64, data: &[u8]) -> Result<()> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_bytes(handle);
        w.write_u64(offset);
        w.write_bytes(data);
        self.send_packet(SSH_FXP_WRITE, &w.buf).await?;
        self.expect_ok_status(id).await
    }

    /// Reads up to `max_bytes` from a remote file (plus returns whether more bytes remain).
    /// `is_cancelled` is polled between 64 KiB chunks so an aborted preview stops early
    /// while still cleanly closing the SFTP handle and keeping the wire stream synchronized.
    pub async fn read_prefix_cancellable<F>(
        &mut self,
        path: &str,
        max_bytes: usize,
        is_cancelled: F,
    ) -> Result<(Vec<u8>, bool)>
    where
        F: Fn() -> bool,
    {
        let handle = self.open_file(path, SSH_FXF_READ).await?;
        let mut out = Vec::with_capacity(max_bytes.min(IO_CHUNK_BYTES));
        let mut truncated = false;
        let res: Result<()> = async {
            let mut offset = 0u64;
            let limit = max_bytes.saturating_add(1);
            while out.len() < limit {
                if is_cancelled() {
                    bail!("cancelled");
                }
                let want = (limit - out.len()).min(IO_CHUNK_BYTES) as u32;
                match self.read_chunk(&handle, offset, want).await? {
                    Some(chunk) if !chunk.is_empty() => {
                        offset += chunk.len() as u64;
                        out.extend_from_slice(&chunk);
                    }
                    _ => break,
                }
            }
            if out.len() > max_bytes {
                out.truncate(max_bytes);
                truncated = true;
            }
            Ok(())
        }
        .await;
        let close = self.close_handle(&handle).await;
        res?;
        close?;
        Ok((out, truncated))
    }

    #[cfg(test)]
    pub async fn read_prefix(&mut self, path: &str, max_bytes: usize) -> Result<(Vec<u8>, bool)> {
        self.read_prefix_cancellable(path, max_bytes, || false)
            .await
    }

    pub async fn download_file_with_progress<F, P>(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        expected_size: Option<u64>,
        is_cancelled: F,
        mut on_bytes: P,
    ) -> Result<u64>
    where
        F: Fn() -> bool,
        P: FnMut(u64),
    {
        let parent = local_path.parent().context("missing download directory")?;
        let (file, tmp) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
        let mut file = tokio::fs::File::from_std(file);
        let handle = self.open_file(remote_path, SSH_FXF_READ).await?;
        let mut total = 0u64;
        let res: Result<()> = async {
            loop {
                if is_cancelled() {
                    bail!("cancelled");
                }
                match self
                    .read_chunk(&handle, total, IO_CHUNK_BYTES as u32)
                    .await?
                {
                    Some(chunk) if !chunk.is_empty() => {
                        let n = chunk.len() as u64;
                        if expected_size.is_some_and(|size| n > size.saturating_sub(total)) {
                            bail!("SFTP download exceeds advertised size");
                        }
                        file.write_all(&chunk).await?;
                        total += n;
                        on_bytes(n);
                    }
                    _ => break,
                }
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        let close = self.close_handle(&handle).await;
        res?;
        close?;
        if expected_size.is_some_and(|size| size != total) {
            bail!("incomplete SFTP download");
        }
        drop(file);
        tmp.persist_noclobber(local_path)?;
        Ok(total)
    }

    #[cfg(test)]
    pub async fn download_file(&mut self, remote_path: &str, local_path: &Path) -> Result<u64> {
        self.download_file_with_progress(remote_path, local_path, None, || false, |_| {})
            .await
    }

    pub async fn upload_file_with_progress<P>(
        &mut self,
        local_path: &Path,
        remote_path: &str,
        overwrite: bool,
        mut on_bytes: P,
    ) -> Result<u64>
    where
        P: FnMut(u64),
    {
        let mut file = tokio::fs::File::open(local_path).await?;
        let creation = if overwrite {
            SSH_FXF_TRUNC
        } else {
            SSH_FXF_EXCL
        };
        let handle = self
            .open_file(remote_path, SSH_FXF_WRITE | SSH_FXF_CREAT | creation)
            .await?;
        let mut total = 0u64;
        let mut buf = vec![0u8; IO_CHUNK_BYTES];
        let res: Result<()> = async {
            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                self.write_chunk(&handle, total, &buf[..n]).await?;
                total += n as u64;
                on_bytes(n as u64);
            }
            Ok(())
        }
        .await;
        let close = self.close_handle(&handle).await;
        res?;
        close?;
        Ok(total)
    }

    #[cfg(test)]
    pub async fn upload_file(&mut self, local_path: &Path, remote_path: &str) -> Result<u64> {
        self.upload_file_with_progress(local_path, remote_path, false, |_| {})
            .await
    }

    pub async fn touch_empty(&mut self, remote_path: &str) -> Result<()> {
        let handle = self
            .open_file(remote_path, SSH_FXF_WRITE | SSH_FXF_CREAT | SSH_FXF_EXCL)
            .await?;
        self.close_handle(&handle).await
    }

    pub async fn mkdir(&mut self, path: &str) -> Result<()> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(path);
        w.write_u32(SSH_FILEXFER_ATTR_PERMISSIONS);
        w.write_u32(0o700);
        self.send_packet(SSH_FXP_MKDIR, &w.buf).await?;
        self.expect_ok_status(id).await
    }

    pub async fn remove_file(&mut self, path: &str) -> Result<()> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(path);
        self.send_packet(SSH_FXP_REMOVE, &w.buf).await?;
        self.expect_ok_status(id).await
    }

    pub async fn rmdir(&mut self, path: &str) -> Result<()> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(path);
        self.send_packet(SSH_FXP_RMDIR, &w.buf).await?;
        self.expect_ok_status(id).await
    }

    pub async fn rename(&mut self, old_path: &str, new_path: &str) -> Result<()> {
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(old_path);
        w.write_str(new_path);
        self.send_packet(SSH_FXP_RENAME, &w.buf).await?;
        self.expect_ok_status(id).await
    }

    pub async fn symlink(&mut self, target_path: &str, link_path: &str) -> Result<()> {
        // OpenSSH sftp-server expects `(targetpath, linkpath)`.
        let id = self.alloc_id();
        let mut w = PacketWriter::new(id);
        w.write_str(target_path);
        w.write_str(link_path);
        self.send_packet(SSH_FXP_SYMLINK, &w.buf).await?;
        self.expect_ok_status(id).await
    }

    pub async fn exists(&mut self, path: &str) -> bool {
        self.lstat(path).await.is_ok()
    }

    /// Removes a batch of remote files, symlinks, or directory trees iteratively,
    /// scanning sizes first so `reporter` receives accurate overall progress.
    pub async fn remove_batch_with_progress(
        &mut self,
        roots: &[String],
        mut reporter: Option<&mut ProgressReporter>,
    ) -> Result<usize> {
        enum DeleteOp {
            File {
                path: String,
                display_name: String,
                size: u64,
            },
            Dir {
                path: String,
            },
        }

        if let Some(ref mut r) = reporter {
            r.progress.scanning = true;
            r.emit_now();
        }

        let mut plan: Vec<DeleteOp> = Vec::new();
        let mut files_total = 0usize;
        let mut bytes_total = 0u64;

        for root in roots {
            let attrs = self.lstat(root).await?;
            let root_name = Path::new(root)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.clone());
            if !attrs.is_dir() || attrs.is_symlink() {
                let size = if attrs.is_symlink() {
                    0
                } else {
                    attrs.size.unwrap_or(0)
                };
                plan.push(DeleteOp::File {
                    path: root.clone(),
                    display_name: root_name,
                    size,
                });
                files_total += 1;
                bytes_total = bytes_total.saturating_add(size);
            } else {
                // Iterative post-order traversal to emit children before their parent rmdir.
                let mut stack: Vec<(String, bool)> = vec![(root.clone(), false)];
                while let Some((dir, expanded)) = stack.pop() {
                    if expanded {
                        plan.push(DeleteOp::Dir { path: dir });
                        continue;
                    }
                    stack.push((dir.clone(), true));
                    let entries = self.readdir(&dir).await?;
                    for entry in entries {
                        let child = join_remote_path(&dir, &entry.name);
                        if entry.attrs.is_dir() && !entry.attrs.is_symlink() {
                            stack.push((child, false));
                        } else {
                            let size = if entry.attrs.is_symlink() {
                                0
                            } else {
                                entry.attrs.size.unwrap_or(0)
                            };
                            plan.push(DeleteOp::File {
                                path: child,
                                display_name: entry.name,
                                size,
                            });
                            files_total += 1;
                            bytes_total = bytes_total.saturating_add(size);
                        }
                        if let Some(ref mut r) = reporter {
                            r.progress.files_total = files_total;
                            r.progress.bytes_total = bytes_total;
                            r.emit_throttled();
                        }
                    }
                }
            }
            if let Some(ref mut r) = reporter {
                r.progress.files_total = files_total;
                r.progress.bytes_total = bytes_total;
                r.emit_throttled();
            }
        }

        if let Some(ref mut r) = reporter {
            r.progress.scanning = false;
            r.progress.files_total = files_total;
            r.progress.bytes_total = bytes_total;
            r.emit_now();
        }

        for op in plan {
            match op {
                DeleteOp::File {
                    path,
                    display_name,
                    size,
                } => {
                    if let Some(ref mut r) = reporter {
                        r.set_current_item(display_name);
                    }
                    self.remove_file(&path).await?;
                    if let Some(ref mut r) = reporter {
                        r.add_bytes(size);
                        r.finish_file();
                    }
                }
                DeleteOp::Dir { path } => {
                    self.rmdir(&path).await?;
                }
            }
        }
        if let Some(ref mut r) = reporter {
            r.emit_now();
        }
        Ok(roots.len())
    }

    /// Removes a remote file, symlink, or directory tree iteratively.
    #[cfg(test)]
    pub async fn remove_recursive(&mut self, root: &str) -> Result<()> {
        self.remove_batch_with_progress(&[root.to_string()], None)
            .await?;
        Ok(())
    }

    /// Downloads a batch of remote files/directories into their local destinations,
    /// scanning sizes first so `reporter` receives accurate overall byte & file progress.
    pub async fn download_batch_with_progress(
        &mut self,
        items: &[(String, PathBuf)],
        mut reporter: Option<&mut ProgressReporter>,
    ) -> Result<()> {
        enum DownloadOp {
            Mkdir(PathBuf),
            Symlink {
                remote_path: String,
                local_path: PathBuf,
                display_name: String,
            },
            File {
                size: Option<u64>,
                remote_path: String,
                local_path: PathBuf,
                display_name: String,
            },
        }

        if let Some(ref mut r) = reporter {
            r.progress.scanning = true;
            r.emit_now();
        }

        let mut plan: Vec<DownloadOp> = Vec::new();
        let mut files_total = 0usize;
        let mut bytes_total = 0u64;

        // Build each tree in a fresh private directory. No existing entry
        // inside the destination can redirect a child write through a link.
        let mut staged = Vec::new();
        for (remote_root, local_dest) in items {
            let parent = local_dest
                .parent()
                .context("missing destination directory")?;
            let stage = crate::ops::private_tempdir_in(parent)?;
            let child = stage.path().join("item");
            staged.push((stage, local_dest));
            let local_dest = &child;
            let attrs = self.lstat(remote_root).await?;
            let root_name = Path::new(remote_root)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| remote_root.clone());

            if attrs.is_symlink() {
                plan.push(DownloadOp::Symlink {
                    remote_path: remote_root.clone(),
                    local_path: local_dest.clone(),
                    display_name: root_name,
                });
                files_total += 1;
            } else if !attrs.is_dir() {
                plan.push(DownloadOp::File {
                    size: attrs.size,
                    remote_path: remote_root.clone(),
                    local_path: local_dest.clone(),
                    display_name: root_name,
                });
                files_total += 1;
                bytes_total = bytes_total.saturating_add(attrs.size.unwrap_or(0));
            } else {
                let mut stack: Vec<(String, PathBuf)> =
                    vec![(remote_root.clone(), local_dest.clone())];
                while let Some((r_dir, l_dir)) = stack.pop() {
                    plan.push(DownloadOp::Mkdir(l_dir.clone()));
                    let entries = self.readdir(&r_dir).await?;
                    for entry in entries {
                        let r_child = join_remote_path(&r_dir, &entry.name);
                        let l_child = l_dir.join(&entry.name);
                        if entry.attrs.is_symlink() {
                            plan.push(DownloadOp::Symlink {
                                remote_path: r_child,
                                local_path: l_child,
                                display_name: entry.name,
                            });
                            files_total += 1;
                        } else if entry.attrs.is_dir() {
                            stack.push((r_child, l_child));
                        } else {
                            plan.push(DownloadOp::File {
                                size: entry.attrs.size,
                                remote_path: r_child,
                                local_path: l_child,
                                display_name: entry.name,
                            });
                            files_total += 1;
                            bytes_total = bytes_total.saturating_add(entry.attrs.size.unwrap_or(0));
                        }
                        if let Some(ref mut r) = reporter {
                            r.progress.files_total = files_total;
                            r.progress.bytes_total = bytes_total;
                            r.emit_throttled();
                        }
                    }
                }
            }
            if let Some(ref mut r) = reporter {
                r.progress.files_total = files_total;
                r.progress.bytes_total = bytes_total;
                r.emit_throttled();
            }
        }

        if let Some(ref mut r) = reporter {
            r.progress.scanning = false;
            r.progress.files_total = files_total;
            r.progress.bytes_total = bytes_total;
            r.emit_now();
        }

        for op in plan {
            match op {
                DownloadOp::Mkdir(dir) => {
                    tokio::fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&dir)
                        .await?;
                }
                DownloadOp::Symlink {
                    remote_path,
                    local_path,
                    display_name,
                } => {
                    if let Some(ref mut r) = reporter {
                        r.set_current_item(display_name);
                    }
                    let target = self.readlink(&remote_path).await?;
                    validate_download_link(&target)?;
                    std::os::unix::fs::symlink(target, &local_path)?;
                    if let Some(ref mut r) = reporter {
                        r.finish_file();
                    }
                }
                DownloadOp::File {
                    size,
                    remote_path,
                    local_path,
                    display_name,
                } => {
                    if let Some(ref mut r) = reporter {
                        r.set_current_item(display_name);
                    }
                    self.download_file_with_progress(
                        &remote_path,
                        &local_path,
                        size,
                        || false,
                        |delta| {
                            if let Some(ref mut r) = reporter {
                                r.add_bytes(delta);
                            }
                        },
                    )
                    .await?;
                    if let Some(ref mut r) = reporter {
                        r.finish_file();
                    }
                }
            }
        }
        for (stage, dest) in staged {
            crate::ops::rename_noreplace(stage.path().join("item"), dest)?;
        }
        if let Some(ref mut r) = reporter {
            r.emit_now();
        }
        Ok(())
    }

    /// Uploads a batch of local files/directories into their remote destinations,
    /// scanning sizes first so `reporter` receives accurate overall byte & file progress.
    pub async fn upload_batch_with_progress(
        &mut self,
        items: &[(PathBuf, String)],
        mut reporter: Option<&mut ProgressReporter>,
    ) -> Result<()> {
        enum UploadOp {
            Mkdir(String),
            Symlink {
                target: String,
                remote_path: String,
                display_name: String,
            },
            File {
                local_path: PathBuf,
                remote_path: String,
                display_name: String,
            },
        }

        if let Some(ref mut r) = reporter {
            r.progress.scanning = true;
            r.emit_now();
        }

        let mut plan: Vec<UploadOp> = Vec::new();
        let mut files_total = 0usize;
        let mut bytes_total = 0u64;

        for (local_root, remote_dest) in items {
            let meta = std::fs::symlink_metadata(local_root)?;
            let root_name = local_root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| local_root.display().to_string());

            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(local_root)?;
                plan.push(UploadOp::Symlink {
                    target: target.to_string_lossy().into_owned(),
                    remote_path: remote_dest.clone(),
                    display_name: root_name,
                });
                files_total += 1;
            } else if !meta.is_dir() {
                plan.push(UploadOp::File {
                    local_path: local_root.clone(),
                    remote_path: remote_dest.clone(),
                    display_name: root_name,
                });
                files_total += 1;
                bytes_total = bytes_total.saturating_add(meta.len());
            } else {
                let mut stack: Vec<(PathBuf, String)> =
                    vec![(local_root.clone(), remote_dest.clone())];
                while let Some((l_dir, r_dir)) = stack.pop() {
                    plan.push(UploadOp::Mkdir(r_dir.clone()));
                    for item in std::fs::read_dir(&l_dir)? {
                        let entry = item?;
                        let l_child = entry.path();
                        let name = entry
                            .file_name()
                            .into_string()
                            .map_err(|_| anyhow!("invalid UTF-8 in upload name"))?;
                        let r_child = join_remote_path(&r_dir, &name);
                        let cmeta = std::fs::symlink_metadata(&l_child)?;
                        if cmeta.file_type().is_symlink() {
                            let target = std::fs::read_link(&l_child)?;
                            plan.push(UploadOp::Symlink {
                                target: target.to_string_lossy().into_owned(),
                                remote_path: r_child,
                                display_name: name,
                            });
                            files_total += 1;
                        } else if cmeta.is_dir() {
                            stack.push((l_child, r_child));
                        } else {
                            plan.push(UploadOp::File {
                                local_path: l_child,
                                remote_path: r_child,
                                display_name: name,
                            });
                            files_total += 1;
                            bytes_total = bytes_total.saturating_add(cmeta.len());
                        }
                        if let Some(ref mut r) = reporter {
                            r.progress.files_total = files_total;
                            r.progress.bytes_total = bytes_total;
                            r.emit_throttled();
                        }
                    }
                }
            }
            if let Some(ref mut r) = reporter {
                r.progress.files_total = files_total;
                r.progress.bytes_total = bytes_total;
                r.emit_throttled();
            }
        }

        if let Some(ref mut r) = reporter {
            r.progress.scanning = false;
            r.progress.files_total = files_total;
            r.progress.bytes_total = bytes_total;
            r.emit_now();
        }

        for op in plan {
            match op {
                UploadOp::Mkdir(r_dir) => {
                    self.mkdir(&r_dir).await?;
                }
                UploadOp::Symlink {
                    target,
                    remote_path,
                    display_name,
                } => {
                    if let Some(ref mut r) = reporter {
                        r.set_current_item(display_name);
                    }
                    self.symlink(&target, &remote_path).await?;
                    if let Some(ref mut r) = reporter {
                        r.finish_file();
                    }
                }
                UploadOp::File {
                    local_path,
                    remote_path,
                    display_name,
                } => {
                    if let Some(ref mut r) = reporter {
                        r.set_current_item(display_name);
                    }
                    self.upload_file_with_progress(&local_path, &remote_path, false, |delta| {
                        if let Some(ref mut r) = reporter {
                            r.add_bytes(delta);
                        }
                    })
                    .await?;
                    if let Some(ref mut r) = reporter {
                        r.finish_file();
                    }
                }
            }
        }
        if let Some(ref mut r) = reporter {
            r.emit_now();
        }
        Ok(())
    }

    async fn expect_ok_status(&mut self, expected_id: u32) -> Result<()> {
        let (pkt_type, payload) = self.recv_packet().await?;
        let mut cur = PacketReader::new(&payload);
        let resp_id = cur.read_u32()?;
        ensure_id(expected_id, resp_id)?;
        if pkt_type != SSH_FXP_STATUS {
            bail!("expected SSH_FXP_STATUS (101), got packet type {pkt_type}");
        }
        let st = parse_status_err(&mut cur)?;
        if st.code == SSH_FX_OK {
            Ok(())
        } else {
            Err(st.into())
        }
    }
}

pub fn join_remote_path(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

fn ensure_id(expected: u32, actual: u32) -> Result<()> {
    if expected != actual {
        bail!("SFTP request ID mismatch: expected {expected}, got {actual}");
    }
    Ok(())
}

fn parse_status_err(cur: &mut PacketReader<'_>) -> Result<SftpStatusError> {
    let code = cur.read_u32()?;
    let message = cur.read_string().unwrap_or_default();
    let _lang = cur.read_string().ok();
    Ok(SftpStatusError { code, message })
}

struct PacketWriter {
    buf: Vec<u8>,
}

impl PacketWriter {
    fn new(req_id: u32) -> Self {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&req_id.to_be_bytes());
        Self { buf }
    }

    fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn write_bytes(&mut self, data: &[u8]) {
        self.write_u32(data.len() as u32);
        self.buf.extend_from_slice(data);
    }

    fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }
}

struct PacketReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PacketReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_u32(&mut self) -> Result<u32> {
        if self.pos + 4 > self.data.len() {
            bail!("truncated SFTP u32");
        }
        let v = u32::from_be_bytes(self.data[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(v)
    }

    fn read_u64(&mut self) -> Result<u64> {
        if self.pos + 8 > self.data.len() {
            bail!("truncated SFTP u64");
        }
        let v = u64::from_be_bytes(self.data[self.pos..self.pos + 8].try_into().unwrap());
        self.pos += 8;
        Ok(v)
    }

    fn read_bytes(&mut self) -> Result<Vec<u8>> {
        let len = self.read_u32()? as usize;
        if self.pos + len > self.data.len() {
            bail!("truncated SFTP byte string (len={len})");
        }
        let slice = self.data[self.pos..self.pos + len].to_vec();
        self.pos += len;
        Ok(slice)
    }

    fn read_string(&mut self) -> Result<String> {
        let bytes = self.read_bytes()?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn read_attrs(&mut self) -> Result<SftpAttrs> {
        let flags = self.read_u32()?;
        let mut attrs = SftpAttrs::default();
        if (flags & SSH_FILEXFER_ATTR_SIZE) != 0 {
            attrs.size = Some(self.read_u64()?);
        }
        if (flags & SSH_FILEXFER_ATTR_UIDGID) != 0 {
            attrs.uid = Some(self.read_u32()?);
            attrs.gid = Some(self.read_u32()?);
        }
        if (flags & SSH_FILEXFER_ATTR_PERMISSIONS) != 0 {
            attrs.permissions = Some(self.read_u32()?);
        }
        if (flags & SSH_FILEXFER_ATTR_ACMODTIME) != 0 {
            attrs.atime = Some(self.read_u32()?);
            attrs.mtime = Some(self.read_u32()?);
        }
        if (flags & SSH_FILEXFER_ATTR_EXTENDED) != 0 {
            let count = self.read_u32()?;
            for _ in 0..count {
                let _k = self.read_bytes()?;
                let _v = self.read_bytes()?;
            }
        }
        Ok(attrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tempfile::TempDir;
    use tokio::process::Command;

    fn find_local_sftp_server() -> Option<&'static str> {
        [
            "/usr/lib/openssh/sftp-server",
            "/usr/libexec/openssh/sftp-server",
            "/usr/libexec/sftp-server",
            "/usr/lib/ssh/sftp-server",
        ]
        .into_iter()
        .find(|candidate| Path::new(candidate).is_file())
    }

    #[test]
    fn only_single_component_sftp_names_are_accepted() {
        for name in ["", "/absolute", "sub/file", "../outside", "name\0"] {
            assert!(directory_name(name.as_bytes().to_vec()).is_err());
        }
        assert!(directory_name(vec![0xff]).is_err());
        for name in [".", ".."] {
            assert!(directory_name(name.as_bytes().to_vec()).unwrap().is_none());
        }
        assert_eq!(
            directory_name(b"file".to_vec()).unwrap().as_deref(),
            Some("file")
        );
        assert!(validate_download_link("/outside").is_err());
        assert!(validate_download_link("../outside").is_err());
        assert!(validate_download_link("sub/file").is_ok());
    }

    #[tokio::test]
    async fn packet_roundtrip_over_in_memory_duplex() {
        let (client_io, mut server_io) = tokio::io::duplex(4096);
        let (cr, cw) = tokio::io::split(client_io);

        let server = tokio::spawn(async move {
            // Expect SSH_FXP_INIT
            let mut hdr = [0u8; 5];
            server_io.read_exact(&mut hdr).await.unwrap();
            assert_eq!(hdr[4], SSH_FXP_INIT);
            let mut ver = [0u8; 4];
            server_io.read_exact(&mut ver).await.unwrap();
            assert_eq!(u32::from_be_bytes(ver), 3);

            // Reply SSH_FXP_VERSION(3)
            let mut reply = Vec::new();
            reply.extend_from_slice(&5u32.to_be_bytes());
            reply.push(SSH_FXP_VERSION);
            reply.extend_from_slice(&3u32.to_be_bytes());
            server_io.write_all(&reply).await.unwrap();
            server_io.flush().await.unwrap();
        });

        let mut client = SftpClient::new(cr, cw);
        assert_eq!(client.init().await.unwrap(), 3);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn full_sftp_crud_against_real_openssh_sftp_server() {
        let Some(server_bin) = find_local_sftp_server() else {
            return;
        };

        let mut child = Command::new(server_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let stdin = child.stdin.take().unwrap();

        let mut sftp = SftpClient::new(stdout, stdin);
        assert_eq!(sftp.init().await.unwrap(), 3);

        let root = TempDir::new().unwrap();
        let root_str = root.path().to_string_lossy().into_owned();
        let real = sftp.realpath(&root_str).await.unwrap();
        assert_eq!(Path::new(&real), root.path());

        // mkdir + upload + stat + read_prefix + readdir
        let sub = join_remote_path(&real, "sub");
        sftp.mkdir(&sub).await.unwrap();

        let local_src = root.path().join("src.txt");
        std::fs::write(&local_src, "hello over sftp v3!").unwrap();
        let remote_file = join_remote_path(&sub, "hello.txt");
        let uploaded = sftp.upload_file(&local_src, &remote_file).await.unwrap();
        assert_eq!(uploaded, 19);

        let attrs = sftp.stat(&remote_file).await.unwrap();
        assert_eq!(attrs.size, Some(19));
        assert!(!attrs.is_dir());

        let (prefix, trunc) = sftp.read_prefix(&remote_file, 5).await.unwrap();
        assert_eq!(prefix, b"hello");
        assert!(trunc);

        let (full, trunc2) = sftp.read_prefix(&remote_file, 64).await.unwrap();
        assert_eq!(full, b"hello over sftp v3!");
        assert!(!trunc2);

        // symlink + lstat + readlink
        let link_path = join_remote_path(&sub, "link.txt");
        sftp.symlink(&remote_file, &link_path).await.unwrap();
        let lattrs = sftp.lstat(&link_path).await.unwrap();
        assert!(lattrs.is_symlink());
        assert_eq!(sftp.readlink(&link_path).await.unwrap(), remote_file);

        // readdir
        let entries = sftp.readdir(&sub).await.unwrap();
        assert_eq!(entries.len(), 2);

        // download_file
        let local_dl = root.path().join("downloaded.txt");
        sftp.download_file(&remote_file, &local_dl).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&local_dl).unwrap(),
            "hello over sftp v3!"
        );

        // A stale or dishonest size must fail closed, without publishing a partial file.
        for size in [0, 5, 20] {
            let path = root.path().join("partial");
            assert!(
                sftp.download_file_with_progress(&remote_file, &path, Some(size), || false, |_| {})
                    .await
                    .is_err()
            );
            assert!(!path.exists());
        }
        assert!(sftp.touch_empty(&remote_file).await.is_err());
        assert!(sftp.upload_file(&local_src, &remote_file).await.is_err());
        assert_eq!(sftp.stat(&remote_file).await.unwrap().size, Some(19));

        let tree = root.path().join("tree");
        let batch = [(sub.clone(), tree.clone())];
        assert!(
            sftp.download_batch_with_progress(&batch, None)
                .await
                .is_err()
        );
        assert!(!tree.exists());
        sftp.remove_file(&link_path).await.unwrap();
        sftp.symlink("hello.txt", &link_path).await.unwrap();
        sftp.download_batch_with_progress(&batch, None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(tree.join("link.txt")).unwrap(),
            b"hello over sftp v3!"
        );
        assert!(
            sftp.download_batch_with_progress(&batch, None)
                .await
                .is_err()
        );
        // A failed remote mkdir or symlink must abort the batch before a cut can delete its source.
        for src in [tree.clone(), tree.join("link.txt")] {
            assert!(
                sftp.upload_batch_with_progress(&[(src, sub.clone())], None)
                    .await
                    .is_err()
            );
        }

        // rename + remove_recursive
        let renamed = join_remote_path(&sub, "renamed.txt");
        sftp.rename(&remote_file, &renamed).await.unwrap();
        assert!(sftp.exists(&renamed).await);
        assert!(!sftp.exists(&remote_file).await);

        sftp.remove_recursive(&sub).await.unwrap();
        assert!(!sftp.exists(&sub).await);

        let _ = child.kill().await;
    }
}
