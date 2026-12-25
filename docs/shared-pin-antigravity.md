# OAuth cho Antigravity trên AgentBridge Shared

ChatGPT tiếp tục dùng `/mcp` và Auth0. Trên máy chủ Shared chạy bằng giao diện Release với `shared-host.json`, quản trị viên có thể bật thêm `/pin/mcp` cho Antigravity. Cả hai đường dẫn dùng cùng origin HTTPS và cùng thiết bị đã ghép nối. Không chuyển token giữa các client.

## Bật cho một thiết bị

1. Kiểm tra thiết bị đã ghép nối và đã có [giới hạn desktop](shared-desktop-only.md). Không tự cấp thêm quyền. File `%LOCALAPPDATA%\AgentBridge-Rust\shared-pin-device.txt` chỉ chứa ID thiết bị dạng `device-` kèm 32 ký tự hex. Nếu thiếu file hoặc thiếu dấu `.desktop-only`, supervisor không bật PIN.
2. Khởi động lại Shared theo quy trình cập nhật. Kiểm tra `/healthz`, discovery của cả hai resource và phản hồi 401 khi thiếu token. Chỉ tiến trình gateway được supervisor cấp cấu hình PIN. Không đặt biến môi trường PIN toàn máy.
3. Trong Antigravity thêm MCP HTTP với `serverUrl` là origin của Shared ghép với `/pin/mcp`. Không thêm header tĩnh. Chọn Authenticate cho đúng server. Callback Release phải khớp chính xác `https://antigravity.google/oauth-callback`. Dùng PKCE S256.
4. Trong **AgentBridge Rust → Cấu hình** kiểm tra nhãn PRODUCTION, client Antigravity, tên miền và mã yêu cầu 8 ký tự khớp trang phê duyệt. Bấm **Làm mới PIN** nếu cần. Chỉ người dùng bấm **Lấy / Copy PIN**, nhập mã 8 chữ số vào trang cùng origin rồi bấm **Cho phép**. Không gửi PIN qua chat. Mã dùng một lần, hết hạn sau 120 giây. Giao diện yêu cầu Windows loại PIN khỏi lịch sử và đồng bộ clipboard. Mã có thể vẫn nằm trong clipboard hiện tại.
5. Kiểm tra 27 tool cơ bản hoặc 52 tool khi đã cấp đủ quyền phát triển (53 nếu bật `execute`). Thử ảnh sau thao tác trên cửa sổ synthetic ở từng client.

## Quyền phát triển của chủ thiết bị

Chỉ khi chủ thiết bị đồng ý, quản trị viên có thể thêm file `<deviceId>.owner-dev` cạnh `<deviceId>.desktop-only`. Nội dung phải đúng ID thiết bị ASCII, không BOM và không xuống dòng. Giữ nguyên file `.desktop-only`. Khi dùng chế độ setup, vẫn cần Full Access tại máy đích.

ChatGPT dùng token Auth0 với các scope đã cấp. Antigravity cần xác thực lại bằng PIN để duyệt cả `files:read`, `files:write` và `dev:execute`. Kiểm tra cảnh báo PowerShell trên trang duyệt. Token PIN cũ vẫn chỉ có 27 tool kể cả sau khi refresh. Quyền phát triển cho phép sửa, xóa tệp và chạy PowerShell với quyền của tài khoản Windows. Giới hạn thư mục làm việc không cô lập toàn bộ tiến trình PowerShell. Chỉ phê duyệt trên máy tin cậy.

Đổi tên riêng file `.owner-dev` sang đuôi `.off` để quay lại 27 tool. Làm mới danh sách trên từng client. Muốn vô hiệu hóa cả các phiên PIN đã cấp trước khi bật lại, dùng **Thu hồi phiên**. Thay đổi catalog không hủy tiến trình đã bắt đầu.

## Vận hành và khôi phục

Release dùng named pipe riêng theo PID của supervisor và gateway, kiểm tra PID hai đầu và từ chối kết nối từ xa. Debug giữ kênh Dev. Vault DPAPI gắn với resource, thiết bị và chủ sở hữu. Access token PIN hiệu lực 15 phút. Refresh token xoay vòng trong 30 ngày. Không thay đổi thời hạn của Auth0.

Để tắt PIN, di chuyển file chọn thiết bị ra khỏi vị trí trên và khởi động lại Shared. Để thu hồi toàn bộ phiên PIN, dùng **Thu hồi phiên** trên đúng giao diện trước khi tắt. Việc tắt endpoint không tự thu hồi các token còn hạn. Giữ nguyên kho DPAPI hiện hành khi rollback, không phục hồi kho token cũ.
