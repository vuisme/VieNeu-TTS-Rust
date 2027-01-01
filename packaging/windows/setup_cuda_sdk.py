#!/usr/bin/env python3
"""Download and assemble a minimal NVIDIA CUDA 12.6 Windows x86_64 build SDK.

- Downloads & SHA256-verifies full `cuda_cudart`, `cuda_cccl`, and `cuda_nvcc` archives.
- Uses HTTP Range requests + CRC32 verification to pull only `include/*` and
  `lib/x64/*.lib` from `cuda_nvrtc`, `libcurand`, and `libcublas` (~85 MB total
  instead of ~750 MB).
"""

from __future__ import annotations

import hashlib
import io
import os
from pathlib import Path
import struct
import sys
import urllib.request
import zipfile
import zlib

REDIST_BASE = "https://developer.download.nvidia.com/compute/cuda/redist/"

FULL_ARCHIVES = [
    (
        "cuda_cudart/windows-x86_64/cuda_cudart-windows-x86_64-12.6.77-archive.zip",
        "7a313bc0c93b1a50bb03aa9783a199ae70c3b66e2d8084da65e8254a8577b925",
    ),
    (
        "cuda_cccl/windows-x86_64/cuda_cccl-windows-x86_64-12.6.77-archive.zip",
        "469b783b6731964170b3d27ae214e97e2a63ec93c57ace3ed4052e6d01261f2e",
    ),
    (
        "cuda_nvcc/windows-x86_64/cuda_nvcc-windows-x86_64-12.6.85-archive.zip",
        "3fb9f76b87c37d02f947354be89b718ad5f2c76b6ab47995265bfa3a068a5e14",
    ),
]

SELECTIVE_ARCHIVES = [
    "cuda_nvrtc/windows-x86_64/cuda_nvrtc-windows-x86_64-12.6.85-archive.zip",
    "libcurand/windows-x86_64/libcurand-windows-x86_64-10.3.7.77-archive.zip",
    "libcublas/windows-x86_64/libcublas-windows-x86_64-12.6.4.1-archive.zip",
]

REQUIRED_OUTPUTS = [
    "bin/nvcc.exe",
    "bin/cudart64_12.dll",
    "nvvm/bin/cicc.exe",
    "include/cuda.h",
    "include/crt/host_config.h",
    "include/cublas_v2.h",
    "include/curand.h",
    "include/nvrtc.h",
    "lib/x64/cuda.lib",
    "lib/x64/cudart.lib",
    "lib/x64/cublas.lib",
    "lib/x64/cublasLt.lib",
    "lib/x64/curand.lib",
    "lib/x64/nvrtc.lib",
]


def http_get_range(url: str, rng: str) -> tuple[int, bytes]:
    req = urllib.request.Request(url, headers={"Range": rng})
    with urllib.request.urlopen(req, timeout=60) as resp:
        return resp.status, resp.read()


def safe_write(dest_root: Path, rel_path: str, data: bytes) -> None:
    rel_clean = rel_path.replace("\\", "/").lstrip("/")
    if not rel_clean or rel_clean.endswith("/") or ".." in rel_clean.split("/"):
        return
    out = (dest_root / rel_clean).resolve()
    if not str(out).startswith(str(dest_root.resolve()) + os.sep):
        raise ValueError(f"Unsafe archive path: {rel_path}")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_bytes(data)


def extract_full_archive(dest_root: Path, rel_url: str, expected_sha256: str) -> None:
    url = REDIST_BASE + rel_url
    name = rel_url.split("/")[0]
    print(f"[full] Downloading {name} ...")
    with urllib.request.urlopen(url, timeout=180) as resp:
        payload = resp.read()
    digest = hashlib.sha256(payload).hexdigest()
    if digest != expected_sha256:
        raise RuntimeError(f"SHA256 mismatch for {name}: {digest} != {expected_sha256}")
    print(f"[full] Verified SHA256 for {name} ({len(payload) / 1024 / 1024:.2f} MiB)")
    with zipfile.ZipFile(io.BytesIO(payload)) as zf:
        for info in zf.infolist():
            if info.is_dir() or "/" not in info.filename:
                continue
            rel = info.filename.split("/", 1)[1]
            safe_write(dest_root, rel, zf.read(info))


def want_selective_entry(rel: str) -> bool:
    norm = rel.replace("\\", "/")
    if norm.startswith("include/") and not norm.endswith("/"):
        return True
    if norm.startswith("lib/x64/") and norm.lower().endswith(".lib") and not norm.lower().endswith("_static.lib"):
        return True
    return False


def extract_selective_archive(dest_root: Path, rel_url: str) -> None:
    url = REDIST_BASE + rel_url
    pkg = rel_url.split("/")[0]
    print(f"[range] Reading ZIP central directory for {pkg} ...")
    status, tail = http_get_range(url, "bytes=-65536")
    eocd = tail.rfind(b"PK\x05\x06")
    if eocd < 0:
        raise RuntimeError(f"Missing EOCD in {pkg}")
    _, _, _, _, _, cd_size, cd_offset, _ = struct.unpack("<4sHHHHIIH", tail[eocd : eocd + 22])
    if status == 206:
        _, cd = http_get_range(url, f"bytes={cd_offset}-{cd_offset + cd_size - 1}")
    else:
        cd = tail[cd_offset : cd_offset + cd_size]

    entries = []
    pos = 0
    while pos + 46 <= len(cd) and cd[pos : pos + 4] == b"PK\x01\x02":
        method = struct.unpack_from("<H", cd, pos + 10)[0]
        crc_exp, comp_sz, uncomp_sz, fn_len, ex_len, cm_len = struct.unpack(
            "<IIIHHH", cd[pos + 16 : pos + 34]
        )
        local_off = struct.unpack_from("<I", cd, pos + 42)[0]
        raw_name = cd[pos + 46 : pos + 46 + fn_len].decode("utf-8", "replace")
        pos += 46 + fn_len + ex_len + cm_len
        if "/" not in raw_name:
            continue
        rel = raw_name.split("/", 1)[1]
        if want_selective_entry(rel):
            entries.append((rel, method, crc_exp, comp_sz, uncomp_sz, local_off))

    fetched_bytes = 0
    for rel, method, crc_exp, comp_sz, uncomp_sz, local_off in entries:
        _, lh = http_get_range(url, f"bytes={local_off}-{local_off + 29}")
        lfn, lex = struct.unpack_from("<HH", lh, 26)
        data_start = local_off + 30 + lfn + lex
        if comp_sz == 0:
            raw = b""
        else:
            _, comp = http_get_range(url, f"bytes={data_start}-{data_start + comp_sz - 1}")
            fetched_bytes += len(comp)
            if method == 0:
                raw = comp
            elif method == 8:
                raw = zlib.decompress(comp, -15)
            else:
                raise RuntimeError(f"Unsupported ZIP method {method} for {rel}")
        if len(raw) != uncomp_sz:
            raise RuntimeError(f"Size mismatch for {rel}: {len(raw)} != {uncomp_sz}")
        crc_got = zlib.crc32(raw) & 0xFFFFFFFF
        if crc_got != crc_exp:
            raise RuntimeError(f"CRC32 mismatch for {rel}: {crc_got:#x} != {crc_exp:#x}")
        safe_write(dest_root, rel, raw)

    print(
        f"[range] Extracted {len(entries)} headers/libs from {pkg} "
        f"(downloaded {fetched_bytes / 1024 / 1024:.2f} MiB)"
    )


def main() -> None:
    if len(sys.argv) != 2:
        print(f"Usage: {sys.argv[0]} <dest_dir>", file=sys.stderr)
        sys.exit(1)
    dest = Path(sys.argv[1]).resolve()
    dest.mkdir(parents=True, exist_ok=True)

    for rel_url, sha in FULL_ARCHIVES:
        extract_full_archive(dest, rel_url, sha)
    for rel_url in SELECTIVE_ARCHIVES:
        extract_selective_archive(dest, rel_url)

    host_cfg = dest / "include" / "crt" / "host_config.h"
    if host_cfg.is_file():
        content = host_cfg.read_text(encoding="utf-8", errors="replace")
        if not content.lstrip().startswith("#ifndef __NV_NO_HOST_COMPILER_CHECK"):
            guard = (
                "#ifndef __NV_NO_HOST_COMPILER_CHECK\n"
                "#define __NV_NO_HOST_COMPILER_CHECK 1\n"
                "#endif\n"
                "#ifndef _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH\n"
                "#define _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH\n"
                "#endif\n\n"
            )
            host_cfg.write_text(guard + content, encoding="utf-8")
            print("[patch] Added MSVC/STL compatibility guards to include/crt/host_config.h")

    missing = [p for p in REQUIRED_OUTPUTS if not (dest / p).is_file()]
    if missing:
        raise RuntimeError(f"Missing expected CUDA SDK files: {missing}")

    print(f"Minimal CUDA 12.6 Windows SDK ready at {dest}")


if __name__ == "__main__":
    main()
