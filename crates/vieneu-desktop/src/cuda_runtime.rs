//! On-demand Windows NVIDIA CUDA 12 runtime DLL manager & preloader.
//!
//! When `vieneu-studio.exe` is compiled with `--features cuda` on Windows, MSVC
//! `/DELAYLOAD` defers loading `nvcuda.dll`, `cublas64_12.dll`, `cublasLt64_12.dll`,
//! `curand64_10.dll`, and `nvrtc64_120_0.dll` so non-NVIDIA PCs start cleanly on CPU.
//! Before `VieNeuEngine` calls into CUDA, `ensure_windows_cuda_loaded` preloads every
//! DLL explicitly (preventing uncaught SEH `0xC06D007E`).

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

use crc32fast::Hasher as Crc32Hasher;
use flate2::write::DeflateDecoder;
use futures_util::StreamExt;
use vieneu_tts::{
    DownloadProgressCallback, DownloadProgressEvent, candle_has_compiled_gpu,
    detect_installed_cuda_major, has_cuda_onnx_provider,
};

pub const NVIDIA_REDIST_BASE_URL: &str = "https://developer.download.nvidia.com/compute/cuda/redist/";

/// Windows CUDA 12.6 DLLs in strict dependency load order (`cublasLt` before `cublas`,
/// `nvrtc-builtins` before `nvrtc`).
pub const REQUIRED_CUDA_DLLS: &[(&str, &str, &str)] = &[
    (
        "cudart64_12.dll",
        "cuda_cudart/windows-x86_64/cuda_cudart-windows-x86_64-12.6.77-archive.zip",
        "bin/cudart64_12.dll",
    ),
    (
        "nvrtc-builtins64_126.dll",
        "cuda_nvrtc/windows-x86_64/cuda_nvrtc-windows-x86_64-12.6.85-archive.zip",
        "bin/nvrtc-builtins64_126.dll",
    ),
    (
        "nvrtc64_120_0.dll",
        "cuda_nvrtc/windows-x86_64/cuda_nvrtc-windows-x86_64-12.6.85-archive.zip",
        "bin/nvrtc64_120_0.dll",
    ),
    (
        "curand64_10.dll",
        "libcurand/windows-x86_64/libcurand-windows-x86_64-10.3.7.77-archive.zip",
        "bin/curand64_10.dll",
    ),
    (
        "cublasLt64_12.dll",
        "libcublas/windows-x86_64/libcublas-windows-x86_64-12.6.4.1-archive.zip",
        "bin/cublasLt64_12.dll",
    ),
    (
        "cublas64_12.dll",
        "libcublas/windows-x86_64/libcublas-windows-x86_64-12.6.4.1-archive.zip",
        "bin/cublas64_12.dll",
    ),
];

#[derive(Debug, Clone, Copy)]
pub struct GpuSupportState {
    pub gpu_compiled: bool,
    pub gpu_driver_present: bool,
    pub cuda_runtime_ready: bool,
    pub gpu_ready: bool,
    pub can_download_cuda_runtime: bool,
    pub cuda_runtime_bytes: u64,
    pub detected_cuda_major: Option<u32>,
}

pub fn cuda_runtime_dir(home: &Path) -> PathBuf {
    home.join("runtime").join("cuda")
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            total = total.saturating_add(std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0));
        }
    }
    total
}

/// Remove stale `.part` or `.delete_on_boot` files left by previous Windows sessions.
pub fn cleanup_stale_cuda_files(home: &Path) {
    let dir = cuda_runtime_dir(home);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Some(name) = p.file_name().and_then(|s| s.to_str())
            && (name.ends_with(".part") || name.ends_with(".delete_on_boot"))
        {
            let _ = std::fs::remove_file(&p);
        }
    }
}

#[cfg(windows)]
fn to_wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn has_windows_nvidia_driver() -> bool {
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };

    let wide: Vec<u16> = "nvcuda.dll\0".encode_utf16().collect();
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 string and `h` is freed if non-null.
    unsafe {
        let h = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if !h.is_null() {
            let _ = FreeLibrary(h);
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn candidate_cuda_search_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![cuda_runtime_dir(home), home.join("runtime")];
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        dirs.push(parent.join("runtime").join("cuda"));
        dirs.push(parent.join("runtime"));
        dirs.push(parent.to_path_buf());
    }
    if let Ok(cuda_path) = std::env::var("CUDA_PATH") {
        let trimmed = cuda_path.trim();
        if !trimmed.is_empty() {
            dirs.push(PathBuf::from(trimmed).join("bin"));
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&path_var) {
            dirs.push(p);
        }
    }
    dirs
}

#[cfg(windows)]
fn find_cuda_dll(home: &Path, dll_name: &str) -> Option<PathBuf> {
    for dir in candidate_cuda_search_dirs(home) {
        let cand = dir.join(dll_name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn inspect_gpu_support(home: &Path) -> GpuSupportState {
    let cuda_runtime_bytes = dir_size_bytes(&cuda_runtime_dir(home));
    let detected_cuda_major = detect_installed_cuda_major(home);

    #[cfg(windows)]
    {
        let onnx_cuda = has_cuda_onnx_provider(home);
        if cfg!(feature = "cuda") {
            let driver = has_windows_nvidia_driver();
            let runtime_ready = REQUIRED_CUDA_DLLS
                .iter()
                .all(|(name, _, _)| find_cuda_dll(home, name).is_some());
            GpuSupportState {
                gpu_compiled: true,
                gpu_driver_present: driver || onnx_cuda,
                cuda_runtime_ready: runtime_ready,
                gpu_ready: (driver && runtime_ready) || onnx_cuda,
                can_download_cuda_runtime: driver,
                cuda_runtime_bytes,
                detected_cuda_major,
            }
        } else {
            GpuSupportState {
                gpu_compiled: onnx_cuda,
                gpu_driver_present: onnx_cuda,
                cuda_runtime_ready: onnx_cuda,
                gpu_ready: onnx_cuda,
                can_download_cuda_runtime: false,
                cuda_runtime_bytes,
                detected_cuda_major,
            }
        }
    }

    #[cfg(not(windows))]
    {
        let avail = candle_has_compiled_gpu() || has_cuda_onnx_provider(home);
        GpuSupportState {
            gpu_compiled: avail,
            gpu_driver_present: avail,
            cuda_runtime_ready: avail,
            gpu_ready: avail,
            can_download_cuda_runtime: false,
            cuda_runtime_bytes,
            detected_cuda_major,
        }
    }
}

/// Explicitly preloads `nvcuda.dll` and all required CUDA runtime DLLs in dependency order
/// before entering `VieNeuEngine` so MSVC `/DELAYLOAD` never raises `0xC06D007E`.
#[cfg(all(windows, feature = "cuda"))]
pub fn ensure_windows_cuda_loaded(home: &Path) -> Result<(), String> {
    use std::sync::OnceLock;
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW, LoadLibraryW, SetDllDirectoryW,
    };

    // Intentionally leak loaded module handles for process lifetime so delay-load hooks
    // always find every DLL mapped in the PEB.
    static PRELOADED: OnceLock<Result<(), String>> = OnceLock::new();

    if let Some(res) = PRELOADED.get() {
        return res.clone();
    }

    let result = (|| -> Result<(), String> {
        if !has_windows_nvidia_driver() {
            return Err("Không phát hiện driver GPU NVIDIA (nvcuda.dll) trên máy tính.".to_string());
        }
        let local_cuda = cuda_runtime_dir(home);
        if local_cuda.is_dir() {
            let wide_dir = to_wide_null(local_cuda.as_os_str());
            // SAFETY: `wide_dir` is a valid NUL-terminated UTF-16 directory path.
            unsafe {
                let _ = SetDllDirectoryW(wide_dir.as_ptr());
            }
        }
        let nvcuda_wide: Vec<u16> = "nvcuda.dll\0".encode_utf16().collect();
        // SAFETY: `nvcuda_wide` is a valid NUL-terminated UTF-16 DLL name.
        unsafe {
            let h = LoadLibraryExW(
                nvcuda_wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            );
            if h.is_null() {
                return Err("Không thể nạp driver NVIDIA (nvcuda.dll).".to_string());
            }
        }
        for (dll_name, _, _) in REQUIRED_CUDA_DLLS {
            let path = find_cuda_dll(home, dll_name).ok_or_else(|| {
                format!(
                    "Thiếu thư viện `{dll_name}` để chạy tăng tốc GPU NVIDIA CUDA. Hãy tải Bộ tăng tốc GPU NVIDIA CUDA trong tab Quản lý Model."
                )
            })?;
            let wide = to_wide_null(path.as_os_str());
            // SAFETY: `wide` is a valid NUL-terminated UTF-16 full file path.
            unsafe {
                let h = LoadLibraryW(wide.as_ptr());
                if h.is_null() {
                    return Err(format!("Không thể nạp thư viện CUDA `{}`.", path.display()));
                }
            }
        }
        Ok(())
    })();

    let _ = PRELOADED.set(result.clone());
    result
}

#[cfg(not(all(windows, feature = "cuda")))]
pub fn ensure_windows_cuda_loaded(_home: &Path) -> Result<(), String> {
    Ok(())
}

/// Deletes downloaded CUDA 12 runtime DLLs, falling back to `.delete_on_boot` rename if
/// Windows currently locks a mapped DLL in this process.
pub fn delete_cuda_runtime_dir(home: &Path) -> u64 {
    let dir = cuda_runtime_dir(home);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let sz = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
        if std::fs::remove_file(&p).is_ok() {
            freed = freed.saturating_add(sz);
        } else if let Some(name) = p.file_name().and_then(|s| s.to_str())
            && !name.ends_with(".delete_on_boot")
        {
            let deferred = dir.join(format!("{name}.delete_on_boot"));
            if std::fs::rename(&p, &deferred).is_ok() {
                freed = freed.saturating_add(sz);
            }
        }
    }
    let _ = std::fs::remove_dir(&dir);
    freed
}

// ============================================================================
// Pure-Rust Streaming HTTP Range ZIP Extractor + CRC32 Verification
// ============================================================================

#[derive(Debug, Clone)]
struct ZipEntryMeta {
    name: String,
    method: u16,
    crc32: u32,
    comp_size: u64,
    uncomp_size: u64,
    local_offset: u64,
}

struct CrcWriter<W: Write> {
    inner: W,
    hasher: Crc32Hasher,
    written: u64,
}

impl<W: Write> CrcWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Crc32Hasher::new(),
            written: 0,
        }
    }

    fn finish(self) -> (W, u32, u64) {
        (self.inner, self.hasher.finalize(), self.written)
    }
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written = self.written.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn parse_central_directory(cd: &[u8]) -> Vec<ZipEntryMeta> {
    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos + 46 <= cd.len() && &cd[pos..pos + 4] == b"PK\x01\x02" {
        let method = read_u16_le(cd, pos + 10);
        let crc32 = read_u32_le(cd, pos + 16);
        let comp_size = read_u32_le(cd, pos + 20) as u64;
        let uncomp_size = read_u32_le(cd, pos + 24) as u64;
        let fn_len = read_u16_le(cd, pos + 28) as usize;
        let ex_len = read_u16_le(cd, pos + 30) as usize;
        let cm_len = read_u16_le(cd, pos + 32) as usize;
        let local_offset = read_u32_le(cd, pos + 42) as u64;
        if pos + 46 + fn_len > cd.len() {
            break;
        }
        let name = String::from_utf8_lossy(&cd[pos + 46..pos + 46 + fn_len]).to_string();
        entries.push(ZipEntryMeta {
            name,
            method,
            crc32,
            comp_size,
            uncomp_size,
            local_offset,
        });
        pos += 46 + fn_len + ex_len + cm_len;
    }
    entries
}

fn find_eocd(tail: &[u8]) -> Option<(u64, u64)> {
    if tail.len() < 22 {
        return None;
    }
    for pos in (0..=tail.len() - 22).rev() {
        if &tail[pos..pos + 4] == b"PK\x05\x06" {
            let cd_size = read_u32_le(tail, pos + 12) as u64;
            let cd_offset = read_u32_le(tail, pos + 16) as u64;
            return Some((cd_offset, cd_size));
        }
    }
    None
}

async fn fetch_range_bytes(
    client: &reqwest::Client,
    url: &str,
    range_header: &str,
) -> Result<(bool, Vec<u8>), String> {
    let resp = client
        .get(url)
        .header(reqwest::header::RANGE, range_header)
        .send()
        .await
        .map_err(|e| format!("Không kết nối được `{url}`: {e}"))?;
    let status = resp.status();
    if status != reqwest::StatusCode::PARTIAL_CONTENT && !status.is_success() {
        return Err(format!("Máy chủ trả HTTP {status} khi tải `{url}`."));
    }
    let is_partial = status == reqwest::StatusCode::PARTIAL_CONTENT;
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Lỗi đọc dữ liệu từ `{url}`: {e}"))?;
    Ok((is_partial, bytes.to_vec()))
}

async fn stream_zip_entry_to_file(
    client: &reqwest::Client,
    url: &str,
    entry: &ZipEntryMeta,
    dest_path: &Path,
    file_index: usize,
    file_total: usize,
    base_done: u64,
    grand_total: u64,
    dll_name: &str,
    progress: Option<&DownloadProgressCallback>,
) -> Result<(), String> {
    let part_path = dest_path.with_extension("dll.part");
    let (_, lhdr) = fetch_range_bytes(
        client,
        url,
        &format!("bytes={}-{}", entry.local_offset, entry.local_offset + 29),
    )
    .await?;
    if lhdr.len() < 30 || &lhdr[0..4] != b"PK\x03\x04" {
        return Err(format!("Local ZIP header không hợp lệ cho `{dll_name}`."));
    }
    let l_fn = read_u16_le(&lhdr, 26) as u64;
    let l_ex = read_u16_le(&lhdr, 28) as u64;
    let data_start = entry.local_offset + 30 + l_fn + l_ex;
    let data_end = data_start + entry.comp_size.saturating_sub(1);

    let resp = client
        .get(url)
        .header(reqwest::header::RANGE, format!("bytes={data_start}-{data_end}"))
        .send()
        .await
        .map_err(|e| format!("Lỗi tải `{dll_name}`: {e}"))?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(format!(
            "Máy chủ không hỗ trợ Range (HTTP {}) khi tải `{dll_name}`.",
            resp.status()
        ));
    }

    let file = std::fs::File::create(&part_path)
        .map_err(|e| format!("Không tạo được tệp tạm `{}`: {e}", part_path.display()))?;
    let crc_writer = CrcWriter::new(file);

    let mut comp_read = 0u64;
    let mut magic_buf = [0u8; 2];
    let mut magic_len = 0usize;
    let mut last_emit = std::time::Instant::now();

    let (actual_crc, actual_size) = match entry.method {
        0 => {
            let mut writer = crc_writer;
            let mut stream = resp.bytes_stream();
            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res.map_err(|e| format!("Lỗi mạng khi tải `{dll_name}`: {e}"))?;
                for &b in &chunk {
                    if magic_len < 2 {
                        magic_buf[magic_len] = b;
                        magic_len += 1;
                    }
                }
                writer
                    .write_all(&chunk)
                    .map_err(|e| format!("Lỗi ghi `{dll_name}`: {e}"))?;
                comp_read = comp_read.saturating_add(chunk.len() as u64);
                if let Some(cb) = progress
                    && last_emit.elapsed() >= std::time::Duration::from_millis(120)
                {
                    emit_progress(
                        cb,
                        dll_name,
                        file_index,
                        file_total,
                        base_done + comp_read,
                        grand_total,
                    );
                    last_emit = std::time::Instant::now();
                }
            }
            let (mut f, crc, sz) = writer.finish();
            let _ = f.flush();
            (crc, sz)
        }
        8 => {
            let mut decoder = DeflateDecoder::new(crc_writer);
            let mut stream = resp.bytes_stream();
            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res.map_err(|e| format!("Lỗi mạng khi tải `{dll_name}`: {e}"))?;
                decoder
                    .write_all(&chunk)
                    .map_err(|e| format!("Lỗi giải nén DEFLATE `{dll_name}`: {e}"))?;
                comp_read = comp_read.saturating_add(chunk.len() as u64);
                if let Some(cb) = progress
                    && last_emit.elapsed() >= std::time::Duration::from_millis(120)
                {
                    emit_progress(
                        cb,
                        dll_name,
                        file_index,
                        file_total,
                        base_done + comp_read,
                        grand_total,
                    );
                    last_emit = std::time::Instant::now();
                }
            }
            let crc_w = decoder
                .finish()
                .map_err(|e| format!("Lỗi hoàn tất giải nén `{dll_name}`: {e}"))?;
            let (mut f, crc, sz) = crc_w.finish();
            let _ = f.flush();
            // Validate PE `MZ` header from written file
            let mut head_f = std::fs::File::open(&part_path)
                .map_err(|e| format!("Không kiểm tra được `{dll_name}`: {e}"))?;
            let _ = io::Read::read(&mut head_f, &mut magic_buf);
            magic_len = 2;
            (crc, sz)
        }
        other => {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!("Phương thức nén ZIP không hỗ trợ ({other}) cho `{dll_name}`."));
        }
    };

    if magic_len < 2 || &magic_buf != b"MZ" {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!("Tệp `{dll_name}` tải về không phải DLL Windows hợp lệ (thiếu MZ)."));
    }
    if actual_size != entry.uncomp_size {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!(
            "Kích thước `{dll_name}` không khớp ({actual_size} != {}).",
            entry.uncomp_size
        ));
    }
    if actual_crc != entry.crc32 {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!(
            "CRC32 `{dll_name}` không khớp ({actual_crc:#010x} != {:#010x}).",
            entry.crc32
        ));
    }
    if dest_path.exists() {
        let _ = std::fs::remove_file(dest_path);
    }
    std::fs::rename(&part_path, dest_path)
        .map_err(|e| format!("Không lưu được `{}`: {e}", dest_path.display()))?;
    if let Some(cb) = progress {
        emit_progress(
            cb,
            dll_name,
            file_index,
            file_total,
            base_done + entry.comp_size,
            grand_total,
        );
    }
    Ok(())
}

fn emit_progress(
    cb: &DownloadProgressCallback,
    dll_name: &str,
    file_index: usize,
    file_total: usize,
    downloaded_bytes: u64,
    total_bytes: u64,
) {
    cb(DownloadProgressEvent {
        phase: "cuda_runtime".to_string(),
        repo: Some("NVIDIA CUDA Runtime".to_string()),
        file: Some(dll_name.to_string()),
        file_index,
        file_total,
        downloaded_bytes,
        total_bytes: Some(total_bytes),
        message: format!(
            "Đang tải {dll_name} ({file_index}/{file_total}) — {:.1}/{:.1} MB",
            downloaded_bytes as f64 / (1024.0 * 1024.0),
            total_bytes as f64 / (1024.0 * 1024.0)
        ),
    });
}

async fn resolve_zip_entries_via_range(
    client: &reqwest::Client,
    url: &str,
) -> Result<Vec<ZipEntryMeta>, String> {
    let (is_partial, tail) = fetch_range_bytes(client, url, "bytes=-65536").await?;
    let (cd_offset, cd_size) =
        find_eocd(&tail).ok_or_else(|| format!("Không tìm thấy EOCD ZIP trong `{url}`."))?;
    let cd = if !is_partial && tail.len() as u64 >= cd_offset + cd_size {
        tail[cd_offset as usize..(cd_offset + cd_size) as usize].to_vec()
    } else {
        let (_, cd_bytes) =
            fetch_range_bytes(client, url, &format!("bytes={cd_offset}-{}", cd_offset + cd_size - 1))
                .await?;
        cd_bytes
    };
    Ok(parse_central_directory(&cd))
}

/// Downloads only the missing NVIDIA CUDA runtime DLLs (CUDA 12.6 ABI, compatible with
/// both CUDA 12 and CUDA 13 NVIDIA drivers) into `<home>/runtime/cuda/` using streaming
/// HTTP `Range` extraction + CRC32 verification (< 2 MB RAM usage).
pub async fn download_windows_cuda12_runtime(
    base_url: &str,
    home: &Path,
    progress: Option<DownloadProgressCallback>,
) -> Result<(), String> {
    let target_dir = cuda_runtime_dir(home);
    std::fs::create_dir_all(&target_dir)
        .map_err(|e| format!("Không tạo được thư mục CUDA runtime: {e}"))?;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| format!("Không khởi tạo HTTP client: {e}"))?;

    let base = base_url.trim_end_matches('/');
    let mut missing: Vec<(&str, &str, &str)> = Vec::new();
    for &spec in REQUIRED_CUDA_DLLS {
        let dest = target_dir.join(spec.0);
        if !dest.is_file() {
            missing.push(spec);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }

    // Fetch ZIP Central Directory once per unique archive
    let mut cd_cache: std::collections::HashMap<String, Vec<ZipEntryMeta>> =
        std::collections::HashMap::new();
    let mut planned: Vec<(String, String, ZipEntryMeta)> = Vec::with_capacity(missing.len());
    let mut grand_total = 0u64;

    for (dll_name, rel_zip, inner_suffix) in missing {
        let url = format!("{base}/{rel_zip}");
        if !cd_cache.contains_key(&url) {
            if let Some(ref cb) = progress {
                cb(DownloadProgressEvent {
                    phase: "cuda_runtime".to_string(),
                    repo: Some("NVIDIA CUDA Runtime".to_string()),
                    file: Some(dll_name.to_string()),
                    file_index: 0,
                    file_total: REQUIRED_CUDA_DLLS.len(),
                    downloaded_bytes: 0,
                    total_bytes: None,
                    message: format!("Đang kiểm tra gói NVIDIA cho `{dll_name}`…"),
                });
            }
            let entries = resolve_zip_entries_via_range(&client, &url).await?;
            cd_cache.insert(url.clone(), entries);
        }
        let entries = cd_cache.get(&url).expect("cached");
        let entry = entries
            .iter()
            .find(|e| e.name.ends_with(&format!("/{inner_suffix}")) || e.name == inner_suffix)
            .cloned()
            .ok_or_else(|| format!("Không tìm thấy `{inner_suffix}` trong `{rel_zip}`."))?;
        grand_total = grand_total.saturating_add(entry.comp_size);
        planned.push((dll_name.to_string(), url, entry));
    }

    let total_files = planned.len();
    let mut base_done = 0u64;
    for (idx, (dll_name, url, entry)) in planned.into_iter().enumerate() {
        let dest = target_dir.join(&dll_name);
        stream_zip_entry_to_file(
            &client,
            &url,
            &entry,
            &dest,
            idx + 1,
            total_files,
            base_done,
            grand_total,
            &dll_name,
            progress.as_ref(),
        )
        .await?;
        base_done = base_done.saturating_add(entry.comp_size);
    }

    if let Some(cb) = progress {
        cb(DownloadProgressEvent {
            phase: "done".to_string(),
            repo: Some("NVIDIA CUDA Runtime".to_string()),
            file: None,
            file_index: total_files,
            file_total: total_files,
            downloaded_bytes: grand_total,
            total_bytes: Some(grand_total),
            message: "Đã tải xong Bộ tăng tốc GPU NVIDIA CUDA (tương thích Driver CUDA 12 & 13)!".to_string(),
        });
    }
    Ok(())
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn build_test_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, raw) in files {
            let mut comp_buf = Vec::new();
            {
                let mut z = flate2::write::DeflateEncoder::new(
                    &mut comp_buf,
                    flate2::Compression::default(),
                );
                z.write_all(raw).unwrap();
                z.finish().unwrap();
            }
            let crc = crc32fast::hash(raw);
            let local_off = out.len() as u32;
            let nb = name.as_bytes();
            // Local file header
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&8u16.to_le_bytes()); // DEFLATE
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(comp_buf.len() as u32).to_le_bytes());
            out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(nb);
            out.extend_from_slice(&comp_buf);

            // Central directory entry
            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&8u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(comp_buf.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(nb);
        }
        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    async fn spawn_range_server(zip_data: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let data = std::sync::Arc::new(zip_data);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let d = data.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let range_val = req.lines().find_map(|l| {
                        let lower = l.to_ascii_lowercase();
                        lower.strip_prefix("range: bytes=").map(|v| v.trim().to_string())
                    });
                    let len = d.len();
                    let (start, end) = match range_val.as_deref() {
                        Some(r) if r.starts_with('-') => {
                            let suffix: usize = r[1..].parse().unwrap_or(len);
                            (len.saturating_sub(suffix), len - 1)
                        }
                        Some(r) => {
                            let (a, b) = r.split_once('-').unwrap();
                            let s: usize = a.parse().unwrap();
                            let e: usize = if b.is_empty() { len - 1 } else { b.parse::<usize>().unwrap().min(len - 1) };
                            (s, e)
                        }
                        None => (0, len - 1),
                    };
                    let body = &d[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{len}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                });
            }
        });
        format!("http://127.0.0.1:{}/archive.zip", addr.port())
    }

    #[tokio::test]
    async fn test_range_zip_extract_and_crc_verification() {
        let mut dll_payload = b"MZ\x90\x00".to_vec();
        dll_payload.extend(vec![0x42u8; 4096]);
        let zip_bytes = build_test_zip(&[
            ("pkg/bin/skip_me.txt", b"ignored"),
            ("pkg/bin/fake_cuda.dll", &dll_payload),
        ]);
        let url = spawn_range_server(zip_bytes).await;
        let client = reqwest::Client::new();
        let entries = resolve_zip_entries_via_range(&client, &url).await.unwrap();
        let entry = entries
            .iter()
            .find(|e| e.name.ends_with("/fake_cuda.dll"))
            .unwrap()
            .clone();

        let tmp = std::env::temp_dir().join(format!("vieneu-cuda-zip-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let dest = tmp.join("fake_cuda.dll");

        stream_zip_entry_to_file(
            &client,
            &url,
            &entry,
            &dest,
            1,
            1,
            0,
            entry.comp_size,
            "fake_cuda.dll",
            None,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), dll_payload);

        // Tampered CRC32 must fail and clean up .part file
        let mut bad_entry = entry;
        bad_entry.crc32 ^= 0xDEAD_BEEF;
        let bad_dest = tmp.join("bad_cuda.dll");
        let err = stream_zip_entry_to_file(
            &client,
            &url,
            &bad_entry,
            &bad_dest,
            1,
            1,
            0,
            bad_entry.comp_size,
            "bad_cuda.dll",
            None,
        )
        .await
        .unwrap_err();
        assert!(err.contains("CRC32"));
        assert!(!bad_dest.exists());
        assert!(!bad_dest.with_extension("dll.part").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
