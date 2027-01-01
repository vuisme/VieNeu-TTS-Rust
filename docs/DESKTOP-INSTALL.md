# Hướng dẫn cài đặt VieNeu TTS Rust Desktop

**VieNeu TTS Rust Desktop** là ứng dụng đọc văn bản tiếng Việt và nhân bản giọng nói có giao diện đồ hoạ tách biệt hoàn toàn khỏi bản dòng lệnh (`vieneu` CLI). Mặc định ứng dụng chạy **CPU** và **tự giải phóng RAM / GPU sau 20 giây ngừng dùng**, đồng thời khuyến nghị **Bản Chuẩn (`v3-Turbo Base`, 48 kHz)** cho hầu hết máy tính phổ thông.

---

## 1. Cài đặt trên macOS (Apple Silicon M1–M4 & Intel)

| Loại máy Mac | Tệp cài đặt | Tăng tốc phần cứng |
| :--- | :--- | :--- |
| Mac M1 / M2 / M3 / M4 (Apple Silicon) | `VieNeu-TTS-Rust-macos-arm64.dmg` | Mặc định CPU · Tuỳ chọn Apple Metal GPU |
| Mac Intel (x86_64) | `VieNeu-TTS-Rust-macos-x86_64.dmg` | CPU (Accelerate + AVX2) |

### Bước 1: Cài đặt đúng cách (tránh lỗi App Translocation)
1. Mở tệp `.dmg` vừa tải về.
2. **Kéo biểu tượng `VieNeu TTS Rust.app` vào thư mục `Applications`**.
3. Đóng cửa sổ `.dmg` và mở ứng dụng từ **Applications / Launchpad** (không chạy trực tiếp bên trong ổ đĩa `.dmg` chỉ đọc).

### Bước 2: Mở ứng dụng lần đầu (xử lý cảnh báo bảo mật Gatekeeper)
Do bản phát hành trực tiếp từ GitHub chưa đăng ký chứng chỉ Apple Developer trả phí (Apple Notarization), macOS Sonoma (14) và Sequoia (15+) sẽ hỏi xác nhận ở lần mở đầu tiên.

- **Cách 1 — Không dùng lệnh (Khuyên dùng):**
  1. Vào **Applications** và bấm đúp mở **VieNeu TTS Rust**.
  2. Nếu macOS hiện *"Apple could not verify 'VieNeu TTS Rust'…"*, bấm **Done (Xong)**.
  3. Mở **System Settings (Cài đặt hệ thống) → Privacy & Security (Quyền riêng tư & Bảo mật)**.
  4. Kéo xuống gần cuối trang, bấm **Open Anyway (Vẫn mở)** cạnh thông báo của *VieNeu TTS Rust*.
  5. Nhập mật khẩu đăng nhập máy Mac (hoặc Touch ID) để xác nhận. Từ những lần sau chỉ cần bấm mở bình thường.

- **Cách 2 — 1 dòng lệnh Terminal (xử lý ngay cả thông báo *"is damaged"* / Quarantine):**
  Mở ứng dụng **Terminal** và dán dòng lệnh sau, nhấn Enter:
  ```bash
  xattr -cr "/Applications/VieNeu TTS Rust.app"
  ```
  Sau đó mở lại **VieNeu TTS Rust** từ thư mục **Applications**.

### Bước 3: Cấp quyền Micro & lưu tệp
- **Quyền Micro (khi thu âm Nhân bản giọng):** Lần đầu bấm **Bắt đầu thu**, chọn **Allow (Cho phép)**.
  - Nếu bạn lỡ bấm *Don't Allow*, mở **System Settings → Privacy & Security → Microphone** và bật công tắc cho **VieNeu TTS Rust**.
  - Nếu ứng dụng không hiện lại hộp thoại xin quyền, có thể đặt lại bằng lệnh:
    ```bash
    tccutil reset Microphone com.vieneu.tts-rust
    ```
- **Quyền thư mục lưu file:** Ứng dụng lưu âm thanh tại `~/Downloads/VieNeu-TTS-Rust`. Nếu bạn từ chối quyền truy cập thư mục `Downloads`, ứng dụng tự động lưu an toàn vào `~/Library/Application Support/VieNeu TTS Rust/exports` để không làm gián đoạn việc xuất file.
- **Không cần quyền Admin:** Toàn bộ bộ giọng AI, giọng đã nhân bản và dữ liệu cập nhật đều nằm trong `~/Library/Application Support/VieNeu TTS Rust` — không bao giờ ghi đè vào bên trong gói `.app`.

> [!TIP]
> Sau khi đã cài đặt lần đầu, các bản cập nhật tải trực tiếp qua nút **Cập nhật** bên trong **VieNeu TTS Rust** không đi qua trình duyệt nên thường không bị gắn lại cờ cách ly (`com.apple.quarantine`) của Gatekeeper.

---

## 2. Cài đặt trên Windows 10 / 11 (x64)

1. Tải tệp `VieNeu-TTS-Rust-Setup-x64.exe` từ [GitHub Releases](https://github.com/vuisme/VieNeu-TTS-Rust/releases).
2. Chạy trình cài đặt. Nếu **Windows SmartScreen** hiện cảnh báo xanh, bấm **More info (Thông tin thêm) → Run anyway (Vẫn chạy)**.
3. Trình cài đặt mặc định cài riêng cho tài khoản hiện tại tại `%LOCALAPPDATA%\Programs\VieNeu TTS Rust` (**không cần quyền Administrator**), tự kiểm tra và cài **Microsoft Edge WebView2** nếu máy chưa có.
4. Nếu máy có card rời NVIDIA, bạn có thể tích chọn tải **Bộ tăng tốc GPU NVIDIA CUDA (~475 MB, hỗ trợ Driver CUDA 12 & 13)** ngay trong Setup hoặc bật sau trong mục **Cài đặt**. Nếu GPU không khởi tạo được, ứng dụng tự động lùi an toàn về ONNX Runtime rồi CPU.

---

## 3. Cài đặt trên Ubuntu / Debian Linux (x64)

Tải tệp `VieNeu-TTS-Rust-linux-amd64.deb` và cài bằng `apt` để tự động cài đủ thư viện giao diện (`libwebkit2gtk-4.1-0`):

```bash
sudo apt install ./VieNeu-TTS-Rust-linux-amd64.deb
```

Sau khi cài xong, mở **VieNeu TTS Rust** từ menu ứng dụng hoặc gõ `vieneu-studio` trong Terminal. Dữ liệu người dùng được lưu tại `~/.local/share/vieneu-tts-rust`.

---

## 4. Lưu ý an toàn & xử lý sự cố nhanh

- **Các tệp cài đặt đều có mã kiểm tra SHA-256** trong `SHA256SUMS-desktop.txt` đi kèm mỗi bản phát hành.
- **Không thấy giọng sau khi mở lần đầu?** Vào tab **Bộ giọng AI** và bấm **Tải về** ở **Bản Chuẩn · v3-Turbo Base** (~520 MB, chỉ cần ~0.7 GB RAM khi đọc).
- **Cần quay lại bản CLI?** Ứng dụng Desktop và công cụ `vieneu` CLI hoàn toàn độc lập; cài hoặc gỡ ứng dụng Desktop không ảnh hưởng đến CLI.
