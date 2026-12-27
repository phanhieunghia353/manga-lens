# Kiểm bản giao bằng trình duyệt thật (tests/qa)

Các luồng kiểm chạy trên **đúng thư mục `Manga-Lens-Local` giải nén từ ZIP sẽ giao**, với model thật, app thật và Edge/Chrome headless dùng profile tạm. Không đụng tới profile trình duyệt của bạn hay bản Manga Lens bạn đang dùng. DevTools, trang thử và API giả chỉ nghe trên 127.0.0.1.

| Luồng | Kiểm gì | Thư mục cần |
| --- | --- | --- |
| `guide.mjs` | Lần mở đầu: hướng dẫn phủ kín app (ngôn ngữ → model → extension/ghép đôi → dịch thử), trang chào của extension, ngôn ngữ chọn ở trang chào sang app, Xem lại / Bỏ qua, mở lại app | **Giải nén mới**, chưa mở lần nào |
| `languages.mjs` | Dịch từ/Dịch sang đồng bộ hai chiều (cả khi app tắt), ngôn ngữ giao diện và sáng/tối trên popup, Tùy chọn, lớp phủ; dịch thật sang tiếng Việt và tiếng Anh | Bất kỳ trạng thái nào |
| `pairing.mjs` | Ghép đôi bằng mã 12 ký tự với profile mới: mã chỉ trong cửa sổ app, mã sai bị từ chối bằng ngôn ngữ của trang, mã đúng gõ trên trang chào, cùng lúc trang tự xin ghép đôi ở nhiều thời điểm quanh lần gửi (ép đúng tình huống tranh chấp khi gửi mã), rồi bỏ bí mật và ghép lại bằng popup; sau mỗi lần ghép đôi thanh trong app phải tắt hẳn suốt 8 giây; trình duyệt giữ bí mật mới | Đã chạy `guide.mjs` (app có model) |
| `translate.mjs` | Nút Dịch hiện khi rê chuột, dịch tới PNG, Gốc/Bản dịch, trình sửa, bảng ảnh dịch hàng loạt, đổi đích sang tiếng Anh, Dịch lại từ ảnh gốc và khóa Lưu trong lúc dịch (cả ở chế độ API) | Bất kỳ trạng thái nào |
| `attacks.mjs` | Trang độc tấn công extension và app thật: đọc trộm ảnh đã dịch khi tải PNG, ảnh giấu trong "Dịch ảnh đang thấy", nút vô hình, sự kiện giả, SSRF, SVG, bom EXIF | Bất kỳ trạng thái nào |
| `patterns.mjs` | 24 kiểu trang đặt ảnh (`site-patterns.mjs`: ảnh trong liên kết inline, ảnh nhỏ đổi ảnh lớn, `display: contents`, ảnh tải muộn, lớp chống lưu ảnh, canvas, hộp xem ảnh có nền tối, hộp `<dialog>`, iframe, shadow DOM, khung cuộn…) trên **Edge và Firefox**: nút Dịch hiện khi rê chuột, "Dịch ảnh đang thấy" lấy đúng ảnh trang đang hiện và bỏ ảnh bị giấu hay bị che. **Không cần app, và không được có Manga Lens nào đang mở** (extension thử sẽ tự tìm app và xin ghép đôi; script từ chối chạy khi thấy app). Chạy trên bản sao của extension với shadow root mở để đọc lớp phủ | `app\dist` của ZIP (`--dist`) |
| `firefox.mjs` | Firefox với app thật: ghép đôi bằng mã trên trang chào, "Dịch ảnh đang thấy" dịch xong một trang và một trang nằm trong liên kết inline `overflow: hidden` | Bất kỳ trạng thái nào |
| `api.mjs` | Dịch bằng API của bạn với API giả trên 127.0.0.1, xác nhận trước khi gửi, thương lượng định dạng JSON, dịch tới PNG, nút Kiểm tra kết nối (sửa form giữa lần kiểm), trần token, từ chối và quay lại GGUF | **Giải nén riêng**, chưa mở lần nào |
| `models.py` | Model thật trên GPU của máy, không mở app: tìm chữ, đọc chữ (NAR; CharSpot trên cả 8 cỡ khung), phục hồi nền; rồi từng GPU "chạy không lỗi nhưng trả về rỗng": Tự động phải chuyển sang CPU và làm đúng, GPU chọn tay phải báo lỗi. Máy không có GPU dùng được: in `SKIP`, mã thoát 3, **không tính là đạt** | Bất kỳ trạng thái nào |
| `gpu.mjs` | GPU hỏng khi app đang mở, `--fault error` (báo lỗi thiết bị) và `--fault silent` (trả về rỗng, không báo lỗi): trang vẫn dịch xong, ba dòng thiết bị trong app tự đổi, log ghi lý do | **Giải nén riêng** trong thư mục tên `qa-…`: luồng sửa code Python của bản đó để làm hỏng GPU |

`languages.mjs`, `translate.mjs` và `api.mjs` tự chuẩn bị: đóng hướng dẫn nếu còn, đưa app về tiếng Việt, chọn GGUF và nạp model nếu chưa có, ghép đôi trình duyệt tạm qua trang chào.

## Cần có

- Windows, Node.js 22.9 trở lên, Edge hoặc Chrome; Firefox cho `patterns.mjs` và `firefox.mjs`.
- File GGUF dịch (ví dụ `C:\Example\Models\Huihui-Qwen3.5-9B-abliterated.Q4_K_M.gguf`).
- Một thư mục ảnh truyện tiếng Nhật gồm `full.png` (một trang), `left.png` và `right.png` (hai nửa của trang đó). Ảnh truyện không commit vào repo; để ở `.runtime\qa-images`.
- **Đóng mọi Manga Lens đang mở.** App chỉ cho một bản chạy, và hai bản cùng lúc làm extension báo "Nhiều app đang mở".
- `guide.mjs` mong Windows để ngôn ngữ hiển thị **tiếng Anh** (nó kiểm lần mở đầu ra tiếng Anh theo Windows, rồi đổi sang tiếng Việt từ trang chào). Trên Windows tiếng Việt, hai phép kiểm đầu sẽ báo sai.

## Chạy

1. Dựng gói: `powershell -NoProfile -ExecutionPolicy Bypass -File scripts\build-windows-release.ps1`.
2. Giải nén ZIP portable vào một thư mục QA mới, ví dụ `.runtime\qa-run\app` (sẽ có `.runtime\qa-run\app\Manga-Lens-Local`).
3. Chạy từng luồng. Mỗi luồng tự mở app, chạy rồi đóng app; kết quả và ảnh chụp nằm trong thư mục `--out`.

```powershell
$app = '.runtime\qa-run\app\Manga-Lens-Local'
$edge = 'C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe'
$gguf = 'C:\Example\Models\Huihui-Qwen3.5-9B-abliterated.Q4_K_M.gguf'
node tests\qa\guide.mjs --browser $edge --app $app --gguf $gguf --images .runtime\qa-images --out .runtime\qa-run\guide
node tests\qa\languages.mjs --browser $edge --app $app --gguf $gguf --images .runtime\qa-images --out .runtime\qa-run\languages
node tests\qa\translate.mjs --browser $edge --app $app --gguf $gguf --images .runtime\qa-images --out .runtime\qa-run\translate
node tests\qa\attacks.mjs --browser $edge --app $app --gguf $gguf --images .runtime\qa-images --out .runtime\qa-run\attacks
$firefox = 'C:\Program Files\Mozilla Firefox\firefox.exe'
node tests\qa\patterns.mjs --browser $edge --firefox $firefox --dist "$app\app\dist" --out .runtime\qa-run\patterns
node tests\qa\firefox.mjs --browser $firefox --app $app --gguf $gguf --images .runtime\qa-images --out .runtime\qa-run\firefox
node tests\qa\api.mjs --browser $edge --app .runtime\qa-api\app\Manga-Lens-Local --gguf $gguf --images .runtime\qa-images --out .runtime\qa-api\api
& "$app\runtimes\python\python.exe" -B -X utf8 tests\qa\models.py --app $app --out .runtime\qa-run\models
$gpu = '.runtime\qa-gpu\app\Manga-Lens-Local'
node tests\qa\gpu.mjs --fault error --browser $edge --app $gpu --gguf $gguf --images .runtime\qa-images --out .runtime\qa-gpu\error
node tests\qa\gpu.mjs --fault silent --browser $edge --app $gpu --gguf $gguf --images .runtime\qa-images --out .runtime\qa-gpu\silent
```

Chạy như trên thì cửa sổ app QA hiện trên màn hình và giành bàn phím mỗi lần script bấm nút: làm phiền người đang dùng máy, và phím họ gõ có thể rơi vào app QA rồi làm hỏng lượt thử. Đang dùng máy thì đặt `aside.ps1` trước lệnh; cả luồng chạy trên một desktop Windows riêng, không hiện gì, cùng kết quả và mã thoát, và mọi thứ nó mở đều tắt theo nó:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File tests\qa\aside.ps1 node tests\qa\guide.mjs --browser $edge --app $app --gguf $gguf --images .runtime\qa-images --out .runtime\qa-run\guide
```

Chạy `guide.mjs` trước, khi thư mục còn mới. Các luồng còn lại có thể dùng cùng thư mục đó, riêng `api.mjs` cần bản giải nén riêng từ ZIP đang kiểm để hộp đồng ý báo đúng một trình duyệt đã ghép đôi, và `gpu.mjs` cần một bản riêng rồi bỏ đi (nó sửa bản đó). `models.py` mất khoảng 50 giây. Mỗi luồng mất khoảng 3–6 phút trên máy kiểm (nạp model khoảng 45 giây, mỗi trang dịch 30–50 giây).

## Đọc kết quả

- Mỗi dòng `ok` / `FAIL` là một phép kiểm, mở đầu bằng giờ máy (`results.json` cũng có `at`), để đối chiếu với nhật ký Windows khi một lượt hỏng; dòng cuối ghi `tên: đạt/tổng`. Mã thoát 0 khi tất cả đạt.
- Mọi lệnh `app.ps1` chỉ thao tác trên app do chính lượt QA khởi động (`MANGA_LENS_QA_PID`; thiếu thì báo lỗi, không bao giờ lấy cửa sổ Manga Lens khác như app của bạn), và `start` hỏng thì cả luồng dừng. Cửa sổ app QA bị thu nhỏ hay co lại (dưới 200 px) thì mọi lệnh trừ `shot` và `close` báo lỗi ngay (`wait` kiểm lại mỗi lần dò), kèm trạng thái và giờ: khi đó Slint không vẽ, và cây UI Automation giữ trang cũ. Gặp lỗi này thì chạy lại luồng đó trên bản giải nén mới, qua `aside.ps1`.
- `<out>\results.json` ghi lại từng phép kiểm và chi tiết; ảnh chụp app và trang ở cùng thư mục.
- Một `FAIL` chưa chắc là lỗi app: xem ảnh chụp và chi tiết trước. Ví dụ trang chào chỉ tự kiểm khi đang được xem, nên luồng phải đưa tab đó lên trước rồi mới kiểm.

## Các phần

- `site-patterns.mjs`, `patterns.mjs`: trang thử từng kiểu đặt ảnh (ảnh tự vẽ, không cần ảnh truyện) và luồng kiểm chúng; `firefox-bidi.mjs`: mở Firefox headless với extension tạm qua WebDriver BiDi, dùng chung cho `patterns.mjs` và `firefox.mjs`.
- `harness.mjs`: mở trình duyệt headless với extension của thư mục QA, trang truyện thử trên 127.0.0.1, DevTools, và các hàm chung (bấm, chụp, đọc chữ gốc/bản dịch, tải PNG, chuẩn bị app).
- `app.ps1`: điều khiển cửa sổ Manga Lens qua UI Automation (mở, chọn GGUF qua hộp chọn file thật, bấm, chọn trong ô chọn, đọc chữ, chụp, đóng). Ghép đôi bằng cách đọc mã 12 ký tự trong cửa sổ app (`h.appCode`) rồi gõ vào trang của extension (`h.typeCode`). Mẫu tên dùng `*` thay cho chữ có dấu. App chỉ đưa vào cây trợ năng phần đang vẽ: cuộn tới ô trước khi `press` / `set`, và không dùng `Out-Null` để tránh bỏ qua lỗi khi không tìm thấy ô nhập.
