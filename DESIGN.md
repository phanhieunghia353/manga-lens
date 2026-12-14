---
name: "Manga Lens"
description: "Mực và giấy: công cụ đọc truyện chạy trên máy, gọn và nói thật."
colors:
  paper: "#F6F4EF"
  sheet: "#FFFFFF"
  shade: "#ECE9E2"
  rule: "#DCD7CC"
  edge: "#827C70"
  ink: "#1A1C20"
  ink-soft: "#575349"
  ink-faint: "#8D877B"
  teal: "#0A6B5A"
  teal-hover: "#085747"
  teal-ink: "#FFFFFF"
  teal-wash: "#DDF0EA"
  alarm: "#A8261C"
  alarm-wash: "#FBE7E4"
  caution: "#7A4F00"
  caution-wash: "#F9EED7"
  sound: "#1D6638"
  dark-paper: "#16181B"
  dark-sheet: "#1F2226"
  dark-shade: "#111316"
  dark-rule: "#2F3338"
  dark-edge: "#7A818A"
  dark-ink: "#ECEAE4"
  dark-ink-soft: "#A9A59C"
  dark-ink-faint: "#767269"
  dark-teal: "#7FD8C2"
  dark-teal-hover: "#A2E5D4"
  dark-teal-ink: "#0C2620"
  dark-teal-wash: "#1D3A33"
  dark-alarm: "#FF8F84"
  dark-alarm-wash: "#3A1E1C"
  dark-caution: "#F0C26B"
  dark-caution-wash: "#352B17"
  dark-sound: "#86D6A0"
  brand-mint: "#9EE1CF"
typography:
  title:
    fontFamily: "\"Be Vietnam Pro\", \"Segoe UI\", system-ui, sans-serif"
    fontSize: "20px"
    fontWeight: 600
    lineHeight: 1.3
    letterSpacing: "-0.2px"
  heading:
    fontFamily: "\"Be Vietnam Pro\", \"Segoe UI\", system-ui, sans-serif"
    fontSize: "15px"
    fontWeight: 600
    lineHeight: 1.35
  body:
    fontFamily: "\"Be Vietnam Pro\", \"Segoe UI\", system-ui, sans-serif"
    fontSize: "14px"
    fontWeight: 400
    lineHeight: 1.5
  label:
    fontFamily: "\"Be Vietnam Pro\", \"Segoe UI\", system-ui, sans-serif"
    fontSize: "13px"
    fontWeight: 500
    lineHeight: 1.35
  caption:
    fontFamily: "\"Be Vietnam Pro\", \"Segoe UI\", system-ui, sans-serif"
    fontSize: "12px"
    fontWeight: 400
    lineHeight: 1.45
rounded:
  control: "6px"
  panel: "10px"
  chip: "999px"
spacing:
  xxs: "2px"
  xs: "4px"
  sm: "8px"
  md: "12px"
  lg: "16px"
  xl: "24px"
  xxl: "32px"
components:
  button-primary:
    backgroundColor: "{colors.teal}"
    textColor: "{colors.teal-ink}"
    typography: "{typography.label}"
    rounded: "{rounded.control}"
    padding: "0 16px"
    height: "32px"
  button-primary-hover:
    backgroundColor: "{colors.teal-hover}"
  button-primary-disabled:
    backgroundColor: "{colors.shade}"
    textColor: "{colors.ink-faint}"
  button-quiet:
    backgroundColor: "{colors.sheet}"
    textColor: "{colors.ink}"
    typography: "{typography.label}"
    rounded: "{rounded.control}"
    padding: "0 12px"
    height: "32px"
  button-quiet-hover:
    backgroundColor: "{colors.shade}"
  button-quiet-disabled:
    textColor: "{colors.ink-faint}"
  field:
    backgroundColor: "{colors.sheet}"
    textColor: "{colors.ink}"
    typography: "{typography.body}"
    rounded: "{rounded.control}"
    padding: "0 10px"
    height: "32px"
  field-error:
    backgroundColor: "{colors.alarm-wash}"
    textColor: "{colors.alarm}"
  segment:
    backgroundColor: "{colors.sheet}"
    textColor: "{colors.ink-soft}"
    typography: "{typography.label}"
    rounded: "{rounded.control}"
    height: "32px"
  segment-selected:
    backgroundColor: "{colors.teal-wash}"
    textColor: "{colors.ink}"
  nav-item:
    backgroundColor: "{colors.shade}"
    textColor: "{colors.ink-soft}"
    typography: "{typography.label}"
    rounded: "{rounded.control}"
    height: "36px"
  nav-item-selected:
    backgroundColor: "{colors.sheet}"
    textColor: "{colors.ink}"
  status-strip:
    backgroundColor: "{colors.shade}"
    textColor: "{colors.ink}"
    typography: "{typography.label}"
    height: "56px"
  stage-chip:
    backgroundColor: "{colors.sheet}"
    textColor: "{colors.ink-soft}"
    typography: "{typography.caption}"
    rounded: "{rounded.chip}"
    padding: "0 10px"
    height: "24px"
  save-bar:
    backgroundColor: "{colors.sheet}"
    textColor: "{colors.ink}"
    typography: "{typography.label}"
    padding: "0 24px"
    height: "56px"
  overlay-toolbar:
    backgroundColor: "{colors.dark-sheet}"
    textColor: "{colors.dark-ink}"
    typography: "{typography.label}"
    rounded: "{rounded.control}"
    height: "32px"
---
# Manga Lens: hệ thiết kế

## Overview

**"Mực và giấy: công cụ nằm im, nói thật, không cướp trang truyện."**

Manga Lens có hai bề mặt: app desktop native (Rust + Slint) quản lý model chạy trên máy, và extension trình duyệt vẽ bản dịch lên trang truyện. Cả hai là bề mặt **Operate**. Người dùng mở app để chuẩn bị rồi để đó; họ đọc truyện ở trình duyệt. Giao diện đúng là giao diện người dùng không phải nghĩ tới.

Phản mẫu cần tránh: nhiều nút Áp dụng, cùng một trạng thái lặp ở nhiều chỗ, chữ giải thích dày đặc, đường dẫn tuyệt đối làm chữ chính, khẩu hiệu ở chân trang.

Thế giới thị giác lấy từ nghề in truyện: **giấy** ấm (không trắng xanh), **mực** gần đen, xám như screentone, và một màu xanh mòng két rút từ logo làm màu hành động. Chữ là Be Vietnam Pro, font thiết kế cho tiếng Việt.

**Key Characteristics:**
- Một màu hành động (teal) dùng cho nút chính, lựa chọn đang bật, focus và liên kết. Màu trạng thái (đỏ, vàng, xanh lá) chỉ xuất hiện khi mang nghĩa, luôn đi kèm chữ.
- Phẳng: chia vùng bằng nền sáng/tối hơn và đường kẻ, không đổ bóng (trừ menu nổi).
- Mật độ vừa phải của công cụ: control cao 32 px, chữ thân 14 px, khoảng cách theo lưới 4 px.
- Theo giao diện sáng/tối của hệ điều hành. Lớp phủ trên trang truyện luôn tối, vì nó nằm trên trang bất kỳ và phải tách khỏi ảnh.
- Động tác đặc trưng: **dải công đoạn**. Bốn công đoạn (Tìm chữ → Đọc chữ → Dịch → Phục hồi nền) nằm thành một hàng, mỗi ô nói đúng trạng thái và thiết bị đang chạy. Thứ tự mang thông tin, nên đây không phải trang trí.

## Colors

Bảng màu ấm, ít bão hòa. Teal là màu duy nhất người dùng nên bấm vào. Giá trị trong front matter là chuẩn; `dark-*` là giao diện tối.

**Primary**
- **Teal** (light `#0A6B5A`, dark `#7FD8C2`): nút chính, mục đang chọn, vòng focus, liên kết. Chữ trên nền teal dùng **Teal Ink**.
- **Teal Wash** (light `#DDF0EA`, dark `#1D3A33`): nền của ô đang chọn trong nhóm chọn và mục điều hướng đang mở.
- **Brand Mint** (`#9EE1CF`): chỉ dùng trong logo, không dùng cho chữ hay control.

**Neutral**
- **Paper**: nền cửa sổ. **Sheet**: bề mặt nổi (ô nhập, thanh Lưu, menu). **Shade**: vùng lùi (dải trạng thái, cột điều hướng).
- **Ink**: chữ chính. **Ink Soft**: chữ phụ, mô tả, thiết bị đang chạy. **Ink Faint**: chữ của control bị khóa.
- **Rule**: đường kẻ chia nhóm, không mang nghĩa. **Edge**: viền control, đạt ≥ 3:1 với mọi nền nó nằm trên.

**State**
- **Alarm**: lỗi, kèm câu nói rõ vấn đề và cách khắc phục. **Caution**: cảnh báo không chặn (ví dụ "Tự động đang chạy CPU vì GPU không nạp được"). **Sound**: chỉ cho trạng thái "đang chạy" trong dải công đoạn.

**The One Action Color Rule.** Mỗi màn hình có nhiều nhất một nút nền teal. Mọi nút khác là nút lặng.

**The Words Carry State Rule.** Màu trạng thái không bao giờ đứng một mình: luôn có chữ hoặc icon mang cùng nghĩa.

Mọi cặp chữ/nền trong `ui-kit/design-tokens.json` được `scripts/design-tokens.mjs` kiểm: chữ thường ≥ 4,5:1, viền control và chữ bị khóa ≥ 3:1. Script in ra các cặp sát ngưỡng nhất mỗi lần chạy.

## Typography

- **Display:** không có. App công cụ không cần chữ trưng bày.
- **Body:** Be Vietnam Pro (OFL, nhúng sẵn trong app và extension), rơi về Segoe UI hoặc font hệ thống cho chữ Nhật/Hàn/Trung.
- **Mono:** không dùng làm phong cách. Chỉ đường dẫn và địa chỉ API, khi cần đọc chính xác, mới dùng font mono hệ thống.

**Character:** Be Vietnam Pro dựng dấu tiếng Việt đúng vị trí ở mọi cỡ, nét hình học vừa phải, đọc rõ ở 12–14 px.

**Hierarchy:**
- **Title** (600, 20 px, 1.3): tên mục đang mở ("Model", "Trình duyệt", "Hệ thống"). Mỗi màn hình một cái.
- **Heading** (600, 15 px, 1.35): tên nhóm thiết lập ("Dịch văn bản", "Tìm vùng chữ"…).
- **Body** (400, 14 px, 1.5): nội dung, giá trị trong ô nhập.
- **Label** (500, 13 px, 1.35): nhãn control, chữ trên nút, mục điều hướng.
- **Caption** (400, 12 px, 1.45): mô tả một dòng dưới control, thiết bị đang chạy, giới hạn hợp lệ.

**The No Fake Hierarchy Rule.** Không chữ in hoa toàn bộ, không giãn chữ, không kicker trên tiêu đề. Thứ bậc đến từ cỡ, độ đậm và khoảng trống.

## Layout

**Desktop:**
- Cửa sổ mặc định 960×640, tối thiểu 820×600.
- Trên cùng là **dải trạng thái** cao 56 px (nền Shade), chạy hết chiều ngang.
- Bên dưới chia hai cột: cột điều hướng 184 px (nền Shade) và vùng nội dung (nền Paper). Vùng nội dung lề 24 px, nội dung rộng tối đa 760 px và canh trái.
- Thanh Lưu dính đáy vùng nội dung, chỉ xuất hiện khi có thay đổi chưa lưu.
- Toàn bộ trang Model (bốn công đoạn và dòng Nâng cao) phải nằm gọn trong cửa sổ mặc định mà không cần cuộn, kể cả khi thanh Lưu đang hiện.

**Hàng cài đặt (mẫu duy nhất trên mọi trang):** bên trái là tên (14 px, 600) và một dòng Caption nói trạng thái thật (thiết bị đang chạy, lý do khóa, lỗi); bên phải là điều khiển. Các hàng chia bằng đường Rule, đệm trên dưới 14 px.
- Hàng chọn model: cột trái cố định 200 px để mọi ô chọn model bắt đầu trên cùng một đường dọc và giãn hết phần còn lại; nhóm thiết bị cố định bên phải.
- Hàng khác: chữ bên trái dùng hết chỗ trống, điều khiển giữ kích thước tự nhiên và canh phải. Không ép câu dài vào cột hẹp.

**Extension:**
- Popup rộng 360 px.
- Trang Tùy chọn là một cột rộng tối đa 640 px, không tab.
- Lớp phủ trên ảnh: thanh công cụ góc trên phải của ảnh, cách mép 8 px. Bảng ảnh trượt từ cạnh phải, rộng 360 px, hoặc toàn màn hình khi trang hẹp hơn 520 px.

**Khoảng cách:** chỉ dùng thang `spacing` trong front matter (2, 4, 8, 12, 16, 24, 32 px).

## Elevation & Depth

Phẳng. Độ sâu đến từ ba tầng nền: Shade (lùi), Paper (mặt bàn), Sheet (nổi). Không dùng viền và bóng cùng lúc.

Ngoại lệ duy nhất là **menu nổi** và **popup chọn**: chúng nằm trên nội dung nên có bóng `0 4px 16px` với mực 24 % (sáng) hoặc đen 48 % (tối), không viền.

## Shapes

- Control (nút, ô nhập, nhóm chọn, mục điều hướng): bo 6 px.
- Bề mặt lớn (menu nổi, bảng ảnh, thanh công cụ lớp phủ): bo 10 px.
- Ô trong dải công đoạn: bo tròn hẳn (pill), vì đây là nhãn trạng thái nhỏ.
- Không viền màu một bên. Muốn nhấn thì dùng nền Wash hoặc icon đầu dòng.

## Components

### Buttons
Nút nói đúng việc nó làm ("Lưu và nạp lại", "Chọn file GGUF…", "Mở thư mục extension"), không "OK" hay "Áp dụng" chung chung.
- **Shape:** cao 32 px, bo 6 px, chữ Label.
- **Primary:** nền Teal, chữ Teal Ink. Mỗi màn hình tối đa một nút.
- **Quiet:** nền Sheet, viền Edge 1 px, chữ Ink.
- **Hover/Focus:** hover đổi nền (Teal Hover / Shade). Focus là vòng 2 px màu Teal, cách control 2 px, luôn thấy khi dùng bàn phím.
- **Disabled:** chữ Ink Faint, nền Shade. Khi control quan trọng bị khóa, lý do luôn hiện ngay cạnh, không chỉ trong tooltip.
- **Busy:** chữ đổi thành việc đang làm ("Đang lưu…"), nút bị khóa, không spinner trang trí.

### Selection
- **Chọn model:** ô chọn (select) với danh sách mỗi mục hai dòng: tên model, và một dòng Caption nói điểm khác biệt ("Nhanh, nhẹ, chạy tốt trên CPU"). Mục không dùng được hiện chữ mờ kèm lý do.
- **Chọn thiết bị:** nhóm chọn ba ô Tự động / CPU / GPU. Ô đang chọn nền Teal Wash, chữ Ink. Ô bị khóa (ví dụ CTD + GPU) chữ Ink Faint, lý do ở Caption bên dưới.
- **Bật/tắt:** công tắc chỉ dùng cho cài đặt có hiệu lực ngay (extension), hoặc cho Phục hồi nền trong form Lưu.

### Inputs
- **Style:** nền Sheet, viền Edge 1 px, cao 32 px, chữ Body.
- **Focus:** viền thành Teal 2 px.
- **Error:** nền Alarm Wash, chữ lỗi Alarm ngay dưới ô, nói giới hạn hợp lệ ("Từ 2.048 đến 16.384").
- Ô số có giới hạn rõ, không có nút tăng/giảm nhỏ khó bấm.

### Status strip (dải trạng thái)
Chỉ báo **sức khỏe** của app: trái là logo và tên, giữa là bốn ô công đoạn, phải là một câu trạng thái tổng và tối đa một hành động khôi phục ("Thử lại", "Mở log").
- **Ô công đoạn:** pill nền Sheet, chỉ gồm chấm màu và tên: xanh đang chạy, vàng đang nạp, đỏ lỗi (tên cũng đỏ), xám tắt hoặc chờ. Chi tiết (thiết bị, lý do) nằm ở dòng của công đoạn đó trong trang Model; dải này không lặp lại. Trình đọc màn hình vẫn đọc đủ chi tiết qua nhãn trợ năng.
- Không có mũi tên nối các ô: trông giống đường dẫn bấm được.

### Save bar (thanh Lưu)
Hiện khi bản nháp khác cấu hình đã lưu. Trái là câu tóm tắt ("2 thay đổi · Lưu sẽ dừng dịch và nạp lại model"); phải là [Bỏ thay đổi] (quiet) và [Lưu và nạp lại] (primary). Khi đang lưu, thanh này thành danh sách các bước với trạng thái từng bước, không có phần trăm giả.

### Navigation
Cột trái ba mục: Model, Trình duyệt, Hệ thống. Mỗi mục có icon nét và nhãn. Mục đang mở nền Sheet, chữ Ink. Đi được bằng phím mũi tên.

### Lớp phủ trên trang (overlay)
Luôn tối (`dark-*`), bo 10 px, nằm trong Shadow DOM đóng.
- **Thanh công cụ:** một nút chính đổi trạng thái (Dịch → Dừng · bước đang chạy → Gốc/Bản dịch) và một nút menu cho các việc phụ.
- Icon SVG nét 1,75 px, cùng một bộ.

## Do's and Don'ts

- Do đặt mỗi thông tin ở đúng một chỗ: trạng thái ở dải trạng thái, lựa chọn ở form, sở thích đọc ở extension.
- Do gộp mọi thay đổi model/thiết bị vào một lần Lưu, có rollback.
- Do ghi thiết bị đang thực chạy ngay dưới lựa chọn thiết bị.
- Do viết lỗi theo mẫu "vấn đề + cách khắc phục".
- Do giữ một chuyển động: thanh Lưu trượt lên 160 ms ease-out khi xuất hiện. Tắt hẳn khi hệ thống bật giảm chuyển động.
- Don't hiện đường dẫn tuyệt đối làm chữ chính; chỉ hiện tên file, đường dẫn đầy đủ nằm ở tooltip và mục Hệ thống.
- Don't viết câu giải thích dài dưới mỗi control; một dòng Caption là tối đa.
- Don't dùng nút "?" mở hộp thoại; giải thích nằm sẵn trong mô tả lựa chọn.
- Don't dùng emoji hay ký tự Unicode (✎ ↻ ↓ ▾) làm icon.
- Don't dùng thẻ lồng thẻ, lưới thẻ giống nhau, số đếm lớn kiểu dashboard, kicker, đánh số mục, chữ gradient, hiệu ứng kính.
- Don't hiện phần trăm khi không biết tổng; chỉ có tải file (biết dung lượng) mới hiện phần trăm.
