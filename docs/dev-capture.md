# Ảnh sau thao tác trên AgentBridge Shared

Build Debug bằng `cargo build --locked`. Cần cập nhật cả gateway và worker trước khi refresh schema trên client. Cờ `dev-capture` chỉ cần cho worker thử nghiệm riêng. Widget `dev-live-preview` vẫn nằm ngoài build mặc định.

## Chọn chế độ trên máy Windows

Auto mặc định của chủ thiết bị sử dụng cùng đường chụp với `screen_screenshot` khi đã được cấp quyền đọc desktop. Ảnh có thể chứa nội dung của **tất cả màn hình**, kể cả các cửa sổ khác. Kiểm tra màn hình trước khi thao tác hoặc chọn `off` với dữ liệu nhạy cảm. Gateway không cấp cờ tự chụp toàn màn hình cho tài khoản chia sẻ. Cờ nội bộ không phải tham số MCP. Worker kiểm tra cửa sổ đích và phiên cả trước và sau khi chụp. Giới hạn 4 triệu pixel và 6 MiB PNG. Mất quyền sẽ bỏ ảnh.

Với chế độ chụp riêng cửa sổ, nếu GDI trả toàn pixel RGB bằng 0, worker thử `PrintWindow` trên đúng HWND với `PW_RENDERFULLCONTENT`. Backend lúc đó là `PrintWindow`. Windows có thể dựng nội dung cửa sổ bằng GPU và để trống vùng nhớ GDI. Worker kiểm tra bảo vệ chụp, phiên, foreground và định danh cửa sổ trước và sau khi lấy ảnh. Nếu không thể xác nhận quyền, ảnh vẫn đen hoặc quá thời gian chờ 950 ms, kết quả giữ trạng thái thao tác và bỏ ảnh. Không lặp thao tác. Chỉ một worker được phép gọi PrintWindow cùng lúc, với tối đa 9 triệu pixel nguồn. Không lưu ảnh lên đĩa.

Vào **Công cụ → Chụp ảnh**. Cấu hình áp dụng cho các phiên có quyền chụp trên máy này. File `capture-mode.txt` trong thư mục dữ liệu chỉ chứa tên chế độ. Khi chưa có cấu hình, mặc định là Auto. Nếu cấu hình không đọc được hoặc có giá trị lạ, worker chọn Manual.

| Chế độ | Khi bỏ qua `autoScreenshot` |
| --- | --- |
| Manual | Gọi riêng `window_screenshot` hoặc `screen_screenshot` khi cần |
| Auto | Sau thao tác thành công, đợi khoảng 45 ms rồi chụp toàn bộ desktop ảo qua ScreenBitBlt nếu được cấp quyền. Phiên chỉ có quyền chụp cửa sổ vẫn giới hạn trong cửa sổ đích |
| Realtime Cache | Sau thao tác đầu tiên, duy trì một khung hình gần nhất trong RAM của worker và đợi khung mới sau mỗi thao tác |

Gateway kiểm tra quyền đọc desktop ngoài quyền thao tác, kèm hạn và định danh phiên nội bộ. Worker chỉ tự chọn chế độ cho yêu cầu có quyền này, hoặc khi dùng MCP stdio với quyền desktop cục bộ. Đường gọi cũ không có thông tin cấp quyền vẫn chụp theo yêu cầu rõ ràng. Thao tác trên đích Shell tách biệt không tự chụp. Không có luồng ảnh tự gửi cho model khi không có tool call.

Realtime giới hạn một cửa sổ cho một worker, một ảnh RGB tối đa 1280 × 800 (2,93 MiB) trong cache. Bộ đệm dựng hình, mã hóa PNG và driver sử dụng thêm bộ nhớ. Không lưu khung hình thành file. Worker dùng ảnh GDI đầu tiên, sau đó thử Windows Graphics Capture trên đúng HWND và D3D11 phần cứng khi kích thước khớp, không vượt giới hạn và có thể giới hạn tần suất. Không dùng capture cả màn hình làm dự phòng. Nhịp nền mục tiêu 1–10 FPS, giảm khi tĩnh hoặc chi phí lấy ảnh cao. Ảnh từ GPU được kiểm tra bằng thời điểm hệ thống của frame.

Worker lên lịch lấy ảnh sau khoảng 18 ms và chỉ nhận frame có thời điểm sau thao tác. Thời gian chờ cache mục tiêu tối đa 90 ms. Khi Windows loại viền vô hình, worker kiểm tra vùng hiển thị qua DWM và đệm đen phần viền để giữ nguyên tọa độ. Nếu thiếu ảnh mới, chụp trực tiếp với cùng kiểm tra foreground. Theo dõi nguồn qua `feedback.backend` gồm `GDI-direct`, `GDI-cache`, `WGC-D3D11` hoặc `GDI-fallback`. Cache tự dừng sau 5 giây không có thao tác phù hợp, khi mất foreground, khóa desktop, đổi chế độ, hết quyền hoặc mất kết nối worker. MCP HTTP không thông báo khi đóng tab, vì vậy trường hợp đó dựa vào thời gian rảnh. Lệnh explicit dừng cache trước khi thao tác.

## Cách gọi

Để ghi đè chế độ UI cho từng lệnh, truyền tham số `autoScreenshot` vào một trong 11 tool sau. Nhóm desktop của Shared có 27 tool trong catalog 52 tool của chủ thiết bị (53 khi bật `execute`).

| Đích | Tool |
| --- | --- |
| `expectedForegroundWindowHandle` | `screen_click`, `screen_double_click`, `screen_right_click`, `mouse_move`, `screen_scroll`, `screen_drag` |
| `windowHandle` | `window_click`, `window_drag`, `window_focus`, `ui_hotkey`, `ui_type_text` |

Không hỗ trợ đích Shell tách biệt. Giữ các điều kiện kiểm tra đích vốn có của tool. Các lệnh giữ, nhả và gia hạn input không chờ chụp ảnh. Với `window_focus` chuyển từ cửa sổ khác nên dùng `window` vì adaptive cần cửa sổ đã ở foreground để lấy ảnh mốc. Ảnh PNG tối đa 6 MiB.

| Giá trị | Hành vi |
| --- | --- |
| Bỏ qua | Dùng cấu hình thiết bị khi đủ quyền. Auto có thể chụp mọi màn hình. Schema không tự điền mặc định. |
| `off` | Không chụp, giữ cấu trúc kết quả cũ. Dùng cho nội dung nhạy cảm |
| `window` | Chờ khoảng 45 ms sau thao tác rồi chụp cửa sổ, tối đa 1280 × 800 |
| `adaptive` | Chụp mốc trước thao tác trong bộ nhớ tạm và chỉ trả ảnh sau nếu thay đổi đáng kể |
| `sheet` | Sáu ảnh tối đa 480 × 300 mỗi ảnh, cách nhau khoảng 100 ms, xếp theo hàng từ trái sang phải, hai cột |

Adaptive tính điểm ảnh thay đổi nếu một kênh RGB lệch ít nhất 24. Ngưỡng gửi là 0,5% diện tích hoặc 32 điểm trong một ô 16 × 16. Thay đổi vị trí hoặc kích thước giữa hai lần chụp cũng được tính. Con trỏ nhấp nháy có thể gây nhiễu và ứng dụng phản hồi chậm có thể chưa kịp vẽ lại.

Shared kiểm tra quyền thao tác và quyền đọc desktop trên thiết bị khi yêu cầu ảnh. Chỉ dùng trên cửa sổ an toàn. Không yêu cầu ảnh khi gõ mật khẩu hoặc có nội dung nhạy cảm. Kiểm tra cờ isPassword phụ thuộc dữ liệu ứng dụng cung cấp và không che nội dung khác. Không có đường chụp toàn màn hình dự phòng.

Kết quả thao tác giữ nguyên, kèm `feedback.status`. Với `captured`, MCP trả một khối image/png trong content, không lặp base64 trong structuredContent. `unchanged` và `skipped` không gửi ảnh. Nếu mất foreground, mất mốc so sánh hoặc gặp lỗi chụp sau thao tác, kiểm tra `feedback.code` trước khi quyết định bước tiếp theo. Không lặp thao tác chỉ vì thiếu ảnh. `frameMs` và `afterInputMs` tính từ khi thao tác trả về, không bao gồm mạng hay suy luận.

## Widget tùy chọn

Trong bản dev-live-preview, mở kết quả `window_screenshot` trên host hỗ trợ MCP Apps rồi bấm Preview. Widget yêu cầu tối đa 10 lần chụp bổ sung qua host trong 5 giây, kiểm tra thiết bị, cửa sổ và PID. Dừng khi ẩn, lỗi, hết giờ hoặc bấm Stop. Lệnh đang trên đường có thể hoàn tất sau Stop. Ảnh đi qua host, widget không gọi ui/update-model-context. Preview làm tăng số lượt gọi, chỉ bật khi cần quan sát.

## Tái hiện

```powershell
cargo check --locked
cargo test --locked --bin agentbridge desktop_only_catalog_reload
cargo test --locked --bin agentbridge -- feedback desktop_only_catalog_reload
# Chỉ chạy trên desktop Windows tương tác rảnh, có thao tác chuột và phím thật trên cửa sổ thử
cargo test --locked --bin agentbridge feedback_windows_fixture -- --ignored --nocapture
```

Trên DINER, mỗi loại chạy ba cặp theo thứ tự tách rồi gộp, cùng chờ 45 ms, cửa sổ 240 × 140. Trung vị tính bằng ms.

| Tool | Tách | Gộp |
| --- | ---: | ---: |
| screen_click | 96 | 77 |
| ui_hotkey | 278 | 261 |
| screen_scroll | 95 | 76 |
| ui_type_text | 385 | 367 |

Tổng 2.558 ms và 2.344 ms với 24 và 12 lần gọi trong 12 cặp đo trên bản dev trước tích hợp. Không tính ảnh khởi động. Hai đường chụp dùng nguồn GDI khác nhau. Đây là mẫu nhỏ gọi trực tiếp trong tiến trình. Sheet mất 659 ms cho cả thao tác và ghép ảnh. Widget đã được thử với host giả lập trong Chrome.

## Kết quả Capture Dev riêng

Trên Plus cá nhân, hai lượt có ACK đúng trong capture-events.jsonl cho thấy window mất 8.874,72 ms từ click đến ACK (2 lần gọi), off mất 7.753,55 ms (3 lần gọi). Theo số đo client do người dùng cung cấp, tổng thời gian gọi thao tác và lấy ảnh lần lượt là 2.645 ms và 3.714 ms. Một lượt off khác có snapshot nhưng thiếu ACK hợp lệ. Không dùng các mẫu này làm kết quả của Shared production hoặc GPT Live.
## Đo lại trên Windows Debug

Chạy từ thư mục dự án trong PowerShell với desktop đang mở khóa. Test di chuyển chuột và click vào checkbox của cửa sổ thử nghiệm. Để trống chuột và bàn phím trong khi chạy. Mỗi mode dùng một tiến trình với thư mục cấu hình riêng.

```powershell
$build = cargo test --locked --bin agentbridge --no-run --message-format=json | ForEach-Object { $_ | ConvertFrom-Json }
if ($LASTEXITCODE -ne 0) { throw 'Test build failed' }
$test = ($build | Where-Object { $_.target.name -eq 'agentbridge' -and $_.profile.test -and $_.executable }).executable
.\scripts\benchmark-capture-modes.ps1 -TestBinary $test
```

Logs dưới `artifacts/capture-modes` chỉ chứa thống kê và thông tin chẩn đoán. Mỗi lượt kiểm tra kích thước, ảnh PNG trả về và SHA-256 thay đổi giữa hai lần click. Thời gian đo từ khi gọi click đến lúc nhận kết quả có ảnh trong tiến trình. CPU tính theo một lõi logic trong cả khoảng đo, gồm thời gian chờ giữa hai click. Bộ nhớ là peak working set của cả tiến trình test. Counter GPU không có dữ liệu cho PID được ghi là null.
