# Dùng AgentBridge khi cần phản hồi ngắn

[Số đo và điều kiện benchmark](efficiency-results.md)

## Thứ tự gọi

Ưu tiên lấy trạng thái qua agent_stats, lọc window_list rồi dùng ui_find hoặc wait_for. Chỉ đọc OCR khi ứng dụng không cung cấp chữ qua UIA. Dùng window_screenshot có crop khi cần bố cục, màu hoặc hình. Với thao tác có autoScreenshot, đặt "off" trên bước trung gian. Mặc định cũ vẫn áp dụng nếu không truyền các cờ. Xem [phân trang, compact và tọa độ](compact.md).

## Discovery và giới hạn

Client MCP hỗ trợ metadata có thể gọi hai lần như sau.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"agentbridge":{"catalog":"brief"}}}}
{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"agentbridge":{"only":"ui_tree"}}}}
```

brief giữ tên, mô tả ngắn, annotations và inputSchema kiểu object tối thiểu theo giao thức. Cần lấy schema chi tiết trước khi gọi. only trả đúng định nghĩa được phép. Không dùng brief để thay thế kiểm tra quyền. Server cache nội dung schema native bất biến theo tên, còn scope, thiết bị, preset và quyền vẫn được xét lại. Client không gửi metadata nhận danh mục đầy đủ. Lần liệt kê external provider có thể vẫn phải khởi động provider để biết tên.

Để chỉ thêm agent_stats vào danh sách thường, dùng `params._meta.agentbridge.extras=true`. Gọi agent_stats với {"summary":true} để nhận một dòng số lệnh đang chạy, đã xong, lỗi và tên lệnh gần nhất. {} trả số lần gọi, lỗi, tổng / trung bình byte JSON và micro giây theo tool. Dữ liệu ở RAM, tối đa 96 cặp phiên và tên tool (tên ASCII tới 96 byte), loại bản ghi cũ nhất khi đầy. Không tính nội dung tham số, các bước con trong execute hoặc các lần đọc agent_stats. Bộ đếm không thay thế audit xác thực.

Trần mặc định cho kết quả tools/call là 16 MiB JSON trước gzip, không gồm vỏ JSON-RPC. Giới hạn ảnh, tác vụ và kênh vận chuyển nhỏ hơn vẫn có hiệu lực. Có thể hạ trần trong params._meta.agentbridge.maxResponseBytes (1024–16777216). Vượt trần trả RESPONSE_LIMIT và cách thu hẹp lượt đọc. Lệnh ghi có thể đã thực hiện, không tự động chạy lại. Đây là giới hạn đầu ra, không phải trần cấp phát heap trong provider.

## Chờ và cache

```json
{"name":"wait_for","arguments":{"processName":"Antigravity","condition":"foreground","timeoutMs":5000}}
{"name":"wait_for","arguments":{"windowHandle":"0x1234","expectedProcessId":123,"controlType":"Button","nameContains":"Usage","condition":"enabled","timeoutMs":5000}}
{"name":"ui_tree","arguments":{"windowHandle":"0x1234","expectedProcessId":123,"compact":true,"cacheMs":2000,"refresh":true}}
```

Thay HWND/PID bằng giá trị thực. wait_for dùng API cửa sổ hoặc UIA, không chụp màn hình. Cửa sổ hỗ trợ exists, not-exists, foreground. UIA hỗ trợ exists, not-exists, enabled, disabled, focused. Chữ cần có trong tên UIA. Timeout 1–30000 ms, mặc định 10000, pollIntervalMs 25–5000, mặc định 200. Một truy vấn Windows đang chạy có thể làm thời gian thực tế vượt deadline. Các thao tác đang chờ không giữ khóa ghi desktop.

window_list và ui_tree mặc định đọc mới. cacheMs từ 1 đến 3000 cho phép dùng lại cùng truy vấn và phiên, refresh=true đọc mới và thay cache. Trả cacheHit và cacheAgeMs. Mỗi Agent có tối đa 4 snapshot, mỗi snapshot tối đa 128 KiB JSON. UI thay đổi bên ngoài có thể làm dữ liệu cũ, luôn đọc mới và dùng guard trước khi thao tác.

## Ảnh, chữ và vùng thay đổi

```json
{"name":"window_screenshot","arguments":{"windowHandle":"0x1234","expectedProcessId":123,"x":20,"y":40,"width":800,"height":450,"grayscale":true}}
{"name":"screen_screenshot","arguments":{"x":20,"y":40,"width":800,"height":450,"ocr":"only"}}
{"name":"screen_screenshot","arguments":{"x":20,"y":40,"width":800,"height":450,"compact":true,"diff":true}}
```

Nếu cần đúng cửa sổ foreground, dùng window_screenshot với windowOnly=true, windowHandle và expectedProcessId. Mã đọc DC của chính HWND, kiểm tra desktop, foreground, PID, hình chữ nhật và chính sách bảo vệ chụp của Windows. Khi DC trả khung toàn đen, thử PrintWindow trên chính HWND với một worker và giới hạn chờ 950 ms. PrintWindow render cả cửa sổ (tối đa 9 triệu pixel) trong RAM, chỉ trả vùng yêu cầu. Khung vẫn đen sẽ bị từ chối. Không chuyển sang chụp desktop khi lỗi. Mặc định windowOnly=false vẫn lấy vùng đang nhìn thấy có thể bị cửa sổ khác che.

grayscale=true tạo PNG xám 8 bit. Giữ PNG màu mặc định nếu màu mang ý nghĩa. ocr="only" chỉ trả chữ và metadata, ocr="both" trả kèm PNG. OCR dùng Windows và ngôn ngữ đã cài tại máy, có thể sai hoặc thiếu chữ. Khi OCR_UNAVAILABLE, dùng UIA hoặc chọn vùng nhỏ hơn. Không gửi dữ liệu sang dịch vụ OCR ngoài.

Với diff=true, giữ ảnh đầu, tiles và frameHash ở client. Lần tiếp theo dùng cùng tham số, thêm previousTiles và ifFrameHash. Nếu unchanged=true thì giữ nguyên ảnh, tile và hash trước đó. Nếu có patch, dán PNG tại patch.x, patch.y tính theo pixel ảnh đầu ra. width và height cấp ngoài là kích thước khung hoàn chỉnh. Nếu có ảnh nhưng không có patch, thay cả ảnh. Sau khi ghép thành công mới cập nhật tiles và frameHash. Khi mất ảnh nền, bỏ cả hai trường tham chiếu để đồng bộ. Server so sánh lưới tối đa 8 × 6, gộp vùng thay đổi và gửi nguyên ảnh nếu hình chữ nhật chiếm từ nửa khung. Diff không dùng cùng OCR only. Không ghi ảnh hoặc mã vùng vào log.

## HTTP và dọn dữ liệu

- Shared thương lượng gzip qua header `Accept-Encoding: gzip` trên POST /mcp và /pin/mcp với JSON 4 KiB–32 MiB có độ dài xác định, chỉ dùng nếu nén nhỏ hơn. Không nén SSE, OAuth hoặc file ảnh riêng.
- AGENTBRIDGE_HTTP_LIMITS=1 bật tối đa 16 kết nối được nhận cùng lúc tại Shared. HTTP/1 giữ kết nối, đóng khi rảnh 300 giây, tính lại sau hoạt động đọc/ghi, hoặc 3600 giây từ khi nhận. TCP keepalive 30 giây. Kết nối nâng cấp WebSocket có heartbeat riêng, không ép ngắt sau một giờ. Client compat giữ tối đa 8 kết nối rảnh mỗi host. Proxy và các client ngoài có chính sách riêng.
- AGENTBRIDGE_RETENTION=1 thêm xoay log quản lý bởi BoundedLog sau 24 giờ khi có lần ghi tiếp, bên cạnh giới hạn 4 MiB và một bản .1. Ảnh tạm tự sinh bởi Chrome DevTools native được giữ tối đa 10 phút, tối đa 32 file, dọn khi runtime kết thúc bình thường. Không xóa file do người dùng chỉ định hay quét toàn bộ TEMP. Nếu tiến trình bị kill đột ngột có thể còn file. Panel và tunnel bên ngoài Rust ghi log riêng.
