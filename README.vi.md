<div align="center">

<img src="extension/icons/128.png" width="96" height="96" alt="Logo Manga Lens">

# Manga Lens

**Đọc truyện raw ngay trên trình duyệt. Dịch bằng chính máy của bạn.**

[English](README.md) · **Tiếng Việt**

![Phiên bản](https://img.shields.io/badge/version-0.26.3-7c5cff)
[![CI](../../actions/workflows/ci.yml/badge.svg?branch=main)](../../actions/workflows/ci.yml)
![Windows x64](https://img.shields.io/badge/Windows-x64-0078d4)
![Ảnh không rời máy](https://img.shields.io/badge/images-stay%20on%20your%20PC-2ea44f)
![Viết bằng Rust + Slint](https://img.shields.io/badge/built%20with-Rust%20%2B%20Slint-dea584)

</div>

---

Manga Lens là một dự án cá nhân nhỏ với một mục tiêu đơn giản: mở một trang truyện bằng thứ tiếng bạn chưa đọc được, bấm **Dịch**, rồi đọc như thể nó đã được dịch sẵn. Chữ gốc được xóa, nền được dựng lại, và bản dịch được vẽ đúng vào chỗ khung thoại cũ.

Mọi thứ chạy trên máy của bạn. Không tài khoản, không thu phí, không máy chủ nào ở giữa. Ảnh truyện không bao giờ rời khỏi máy.

<p align="center"><img src="docs/screenshots/translate-before-after.png" width="860" alt="Một trang truyện tiếng Nhật trước và sau khi Manga Lens dịch sang tiếng Anh"></p>
<p align="center"><sub>Trang mẫu vẽ riêng cho README, dịch sang tiếng Anh trên laptop dùng GPU tích hợp Intel trong khoảng 25 giây.</sub></p>

## ✨ Điểm nổi bật

- **Một cú bấm trên ảnh.** Rê chuột lên trang, bấm **Dịch**, xong. Dịch nhiều ảnh một lúc từ bảng ảnh.
- **Riêng tư từ thiết kế.** Ảnh không bao giờ rời máy. Chữ cũng ở trên máy, trừ khi bạn tự chọn dùng API của mình.
- **Kết quả sạch.** Tìm vùng chữ, đọc chữ, dịch, xóa chữ gốc và dựng lại nền, rồi mới dàn bản dịch lên ảnh.
- **Sửa tay được hết.** Sửa từng vùng chữ, đối chiếu chữ gốc với bản dịch, xuất trang thành PNG.
- **Dùng model của bạn.** Chọn bất kỳ file GGUF dịch nào bạn có sẵn, hoặc tải model mặc định bằng một nút.
- **…hoặc API của bạn.** OpenAI, OpenRouter, DeepSeek, Ollama, LM Studio hay bất kỳ địa chỉ kiểu OpenAI nào, bằng key của bạn. Chỉ gửi chữ, không bao giờ gửi ảnh.
- **Dùng GPU khi có thể.** Thiết kế cho GPU Intel, AMD và NVIDIA (Vulkan và DirectML), có dự phòng CPU báo rõ ràng. Hiện mới kiểm trên Intel Arc.
- **Portable.** Giải nén là chạy. Không bộ cài, không phải cài Python, PyTorch hay CUDA Toolkit.

## 🔍 Cách hoạt động

Hai phần làm việc cùng nhau: **app Windows** (`MangaLens.exe`) nạp và giữ model trong bộ nhớ, và **extension trình duyệt** (Edge, Chrome hoặc Firefox) lấy ảnh trên trang rồi vẽ bản dịch đè lên.

```mermaid
flowchart LR
    page["🖼️ Trang truyện<br/>trên trình duyệt"] -->|pixel| detect
    subgraph app["MangaLens.exe · trên máy bạn"]
        direction LR
        detect["Tìm vùng chữ"] --> ocr["Đọc chữ"] --> translate["Dịch"] --> restore["Dựng lại nền"]
    end
    restore -->|chữ + ảnh sạch| result["✨ Trang đã dịch<br/>(và xuất PNG)"]
```

Model dịch chỉ thấy chữ của chính ảnh đang dịch: không glossary, không lịch sử các trang trước, và không có bộ lọc nội dung.

## 🚀 Bắt đầu

> **Bản hiện tại: 0.26.3.** Thay đổi từng bản nằm trong [CHANGELOG](CHANGELOG.md).

Hiện Manga Lens giao dạng **ZIP portable** (chưa có bộ cài):

| File | Là gì |
| --- | --- |
| `manga-lens-local-windows-x64-0.26.3.zip` | App Windows portable, có sẵn extension trong `app\dist` |
| `manga-lens-chromium-0.26.3.zip`, `manga-lens-firefox-0.26.3.zip` | Extension riêng (vẫn cần app đang chạy) |
| `SHA256SUMS-0.26.3.txt` | Mã SHA-256 của các file trên |

Lần đầu mở, app hiện hướng dẫn phủ kín cửa sổ với bốn bước ngắn: ngôn ngữ, model, extension và ghép đôi, dịch thử. Bỏ qua được, và mở lại ở trang **Hệ thống**. Chi tiết từng bước:

1. **Giải nén toàn bộ ZIP** vào một thư mục riêng rồi mở `MangaLens.exe`. Exe chưa ký số: nếu Windows hiện "Windows protected your PC", bấm **More info → Run anyway**.
   > 💡 Máy có nhiều tài khoản Windows (máy gia đình, phòng máy): giải nén vào thư mục chỉ tài khoản của bạn ghi được, ví dụ trong `C:\Users\<tên bạn>`. Ở thư mục chung như `C:\`, tài khoản khác có thể sửa file của app và đọc bộ đệm ảnh, bản dịch của bạn.
2. **Chọn model dịch** ở trang **Model**: **Chọn file GGUF có sẵn…** nếu bạn đã có, hoặc **Tải model mặc định (5,6 GB)**. Chọn Tự động, CPU hay GPU cho từng bước nếu muốn, rồi bấm **Lưu và nạp model** và chờ dòng **Sẵn sàng dịch**.
3. **Nạp extension** ở trang **Trình duyệt**, làm theo các bước hiện ra (Edge/Chrome: bật Developer mode rồi Load unpacked; Firefox: about:debugging → Load Temporary Add-on).
4. **Ghép đôi một lần cho mỗi hồ sơ trình duyệt.** Bấm biểu tượng Manga Lens trên thanh công cụ. App hiện **mã 12 ký tự** (ví dụ `K7QM-4XPA-9RT2`); gõ mã vào popup rồi bấm **Ghép đôi**. Không thấy mã trong app thì đừng gõ. Trước khi ghép đôi, app chỉ trả lời trình duyệt để được tìm thấy và để ghép đôi; gửi ảnh hay đổi cài đặt đều cần trình duyệt đã ghép đôi, và extension chỉ gửi ảnh cho app đã chứng minh đúng là Manga Lens.
5. **Dịch.** Mở trang truyện, rê chuột lên ảnh và bấm **Dịch** ở góc ảnh. Cũng có thể bấm chuột phải vào ảnh → **Dịch ảnh bằng Manga Lens**.
6. **Chỉnh sửa.** Sau khi dịch, nút **⋯** có **Sửa vùng chữ**, **Xem chữ gốc và bản dịch**, **Tải ảnh PNG** và **Dịch lại từ ảnh gốc**. Popup có **Dịch ảnh đang thấy**, **Mở bảng ảnh** và **Tùy chọn khác**.

Giữ app mở khi đọc: model nằm sẵn trong bộ nhớ, nên mỗi trang được dịch mà không phải nạp lại gì. Đóng app là tắt hết.

**Gỡ:** đóng app rồi chạy `Uninstall.exe` cùng thư mục. File GGUF bạn chọn ở ngoài không bao giờ bị xóa; extension gỡ riêng trong trình duyệt.

## 🔑 Dịch bằng API của bạn

Thay cho model trên máy, app có thể gửi **chữ** (không bao giờ gửi ảnh, địa chỉ hay tiêu đề trang) tới một API kiểu OpenAI bằng key của bạn. Tìm, đọc và xóa chữ vẫn chạy trên máy, và bạn tiết kiệm khoảng 7 GB RAM và đĩa vì không phải nạp model dịch.

1. Trang **Model** → **Cách dịch**: chọn **API của bạn**.
2. Chọn nhà cung cấp: OpenAI, OpenRouter, DeepSeek, Ollama hoặc LM Studio (hai cái sau chạy trên máy, không cần key), hoặc **Tự nhập** địa chỉ đầy đủ tới `/chat/completions` (`https`, hoặc `http` chỉ với `127.0.0.1` / `[::1]`).
3. Nhập tên model và key, đặt **Trần token mỗi ngày** nếu muốn (nên đặt thêm giới hạn chi tiêu ở trang của nhà cung cấp). **Kiểm tra kết nối** gửi một câu mẫu cố định tới địa chỉ đang điền rồi báo kết quả, không lưu cấu hình (số token nó dùng vẫn tính vào trần trong ngày).
4. Trước khi dịch trang qua một địa chỉ mới, app hỏi bạn đồng ý và nói rõ gửi gì, gửi cho ai, và bao nhiêu trình duyệt đã ghép đôi sẽ dịch qua đó.

Key chỉ nằm trong app, được mã hóa bằng tài khoản Windows của bạn và gắn với đúng địa chỉ đó: đổi địa chỉ là phải nhập lại key. Extension không bao giờ thấy key; nó chỉ hiện "Dịch qua API: tên máy chủ". **Xóa key** xóa key và tắt API.

## 🧠 Model và thiết bị

<p align="center"><img src="docs/screenshots/app-models.png" width="760" alt="Trang Model của app Manga Lens: model dịch, tìm chữ, đọc chữ và phục hồi nền, mỗi bước chọn Tự động, CPU hoặc GPU"></p>

Mỗi bước dùng một model, chọn ở trang **Model**. Lưu kiểm từng model trước (model dịch được dịch thử), rồi mới ghi cấu hình. Nếu một bước không nạp được, app giữ cấu hình cũ và nói rõ lý do.

| Bước | Lựa chọn | Thiết bị |
| --- | --- | --- |
| Dịch văn bản | File GGUF bất kỳ (một file, có chat template). Mặc định tải: **Huihui Qwen3.5-9B abliterated Q4_K_M**, bản không bị giới hạn nội dung | llama.cpp b12977 (v1.1.1), Vulkan: Tự động / CPU / GPU |
| Tìm vùng chữ | **PP-OCRv6 small** (mặc định) hoặc CTD | PP: Tự động / CPU / GPU (DirectML); CTD chỉ CPU |
| Đọc chữ (OCR) | **NAR R16** (mặc định), CharSpot small, Manga OCR | NAR và CharSpot: Tự động / CPU / GPU (DirectML); Manga OCR chỉ CPU |
| Phục hồi nền | LaMa: xóa chữ gốc và dựng lại nền; bật/tắt được | Tự động / CPU / GPU (DirectML) |

- Mỗi bước ghi thiết bị đang chạy thật. Tự động mà phải chạy CPU thì dòng đó màu vàng kèm lý do. Chọn GPU bằng tay mà không dùng được thì Lưu thất bại, không âm thầm chuyển sang CPU.
- **Nâng cao** chỉnh độ dài ngữ cảnh, số token tối đa và nhiệt độ của model dịch.
- CharSpot và NAR có trọng số **phi thương mại (CC BY-NC-SA 4.0)**.
- ZIP đã kèm Python, các model tìm chữ, đọc chữ, phục hồi nền và llama.cpp. Chỉ model dịch là tải riêng hoặc chọn file có sẵn. Nên chừa khoảng 25 GB trống.

## 🌐 Ngôn ngữ và giao diện

Mọi thứ nằm ở trang **Ngôn ngữ & giao diện** và áp dụng ngay.

| Lựa chọn | Có gì | Áp dụng cho |
| --- | --- | --- |
| Dịch từ | Tiếng Nhật (bộ đọc chữ hiện chỉ đọc tiếng Nhật) | Mọi ảnh dịch sau đó |
| Dịch sang | Việt, Anh, Hàn, Trung, Pháp, Đức, Tây Ban Nha, Thái, Indonesia | Mọi ảnh dịch sau đó |
| Ngôn ngữ giao diện | Tiếng Việt, English | App, `Uninstall.exe`, popup, Tùy chọn, nút và bảng trên trang truyện, thông báo lỗi |
| Sáng / tối | Tự động (theo Windows), Sáng, Tối | App và extension |

Popup cũng đổi được Dịch từ / Dịch sang và đồng bộ với app theo cả hai chiều. Khi app đang tắt, popup giữ lựa chọn rồi gửi sang app khi app mở lại. Ngôn ngữ giao diện đổi được trong app hoặc trên trang chào của extension; sáng/tối chỉ đổi trong app.

## 🔒 Quyền riêng tư và bảo mật

- **Không có gì mở ra mạng.** Mọi cổng chỉ nghe trên **127.0.0.1**: 8767–8770 cho extension (cổng trống đầu tiên), và 18872, 18873, 18874, 18881 cho các model, mỗi lần chạy có khóa bí mật riêng.
- **Không có gì tự gửi đi.** Mạng chỉ dùng khi bạn bấm Tải model mặc định (từ Hugging Face, kiểm SHA-256 đã ghim trước khi dùng), khi bạn dùng **API của bạn** hay **Kiểm tra kết nối** (chữ, không bao giờ là ảnh, gửi tới địa chỉ bạn chọn), và khi extension đọc ảnh mà trang đang hiện từ chính máy chủ của trang đó. App không gửi số liệu sử dụng đi đâu.
- **Nhật ký cố tình nhàm chán.** App ghi nhật ký tiếng Anh vào `app\.runtime\logs\manga-lens.log` để tìm lỗi: mở và đóng app, nạp model và thiết bị, các bước Lưu, ghép đôi, lỗi API (chỉ loại lỗi và mã HTTP). **Không bao giờ ghi** key, ảnh, chữ đọc được trong ảnh, bản dịch, lời nhắn gửi model hay địa chỉ trang web; thư mục người dùng Windows được viết là `%USERPROFILE%`. Tối đa 2 file × 1 MB, chỉ nằm trên máy. Tắt, mở thư mục hay xóa ở **Hệ thống → Nhật ký (log)**.
- **Bí mật gắn với bạn.** Key API và danh sách trình duyệt đã ghép đôi được mã hóa theo tài khoản Windows của bạn (DPAPI); chép sang máy hay tài khoản khác thì không dùng được.
- Cách báo lỗi bảo mật và những gì Manga Lens bảo vệ: [SECURITY.md](SECURITY.md) (tiếng Anh). Thư viện Rust được quét bằng `cargo audit` và `cargo deny` (chính sách ở `deny.toml`).

## 💾 Dữ liệu và cập nhật

- Cấu hình nằm ở `app\.runtime\settings.json` (model, thiết bị) và `app\.runtime\preferences-v2.json` (ngôn ngữ, sáng/tối). Log ở `app\.runtime\logs`. Cache kết quả giữ tối đa 100 ảnh hoặc 256 MiB, bỏ mục không dùng sau 24 giờ.
- Mỗi thư mục portable giữ dữ liệu riêng. **Cập nhật:** đóng app cũ, giải nén bản mới vào thư mục khác, chọn lại GGUF và nạp lại extension từ thư mục mới.

## 🚧 Thành thật về hiện trạng

Manga Lens đã đủ tốt để đọc hằng ngày, nhưng vẫn đang được làm tiếp:

- GPU mới được kiểm trên Intel Arc 130T (32 GB RAM). NVIDIA, AMD và Windows cài sạch chưa kiểm.
- Exe chưa ký số.
- OCR đôi khi đọc sai chữ hiếm hoặc chữ trên nền rối. Model dịch có thể đổi tên riêng, và hai lần dịch có thể cho câu hơi khác nhau. Chữ bịa của truyện (như Made in Abyss) vẫn ra chữ rác; xóa các vùng đó trong Sửa vùng chữ.
- Chưa có cách nhập cấu hình từ bản cũ.

## 🛠️ Phát triển

Muốn tự build hay góp sức? [CONTRIBUTING.md](CONTRIBUTING.md) (tiếng Anh) giải thích cấu trúc, cách build và chạy test, và quy tắc viết code. Lỗi bảo mật xin báo riêng, như hướng dẫn trong [SECURITY.md](SECURITY.md).

| Thư mục | Có gì |
| --- | --- |
| `crates/core` | Engine Rust: API cho extension, hàng đợi, cache, quản lý model |
| `crates/app` | App Slint và `Uninstall.exe` |
| `crates/ui` | Giao diện `.slint` |
| `crates/sys` | Mã Windows duy nhất được dùng `unsafe` |
| `reader/` | Các worker Python chạy model xử lý ảnh |
| `extension/` | Mã nguồn extension, build ra `dist/` |

[Giấy phép bên thứ ba](THIRD_PARTY.md) · [Lịch sử thay đổi](CHANGELOG.md) · [Giấy phép: AGPL-3.0-or-later](LICENSE)

---

<div align="center">

Làm bằng cả tấm lòng, từng khung thoại một. 💬

</div>
