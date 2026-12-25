# Owner trusted trên AgentBridge Shared

Mặc định tắt. Chính sách chỉ miễn duyệt lại ở tầng AgentBridge cho thao tác đã được chủ thiết bị cấp rõ ràng. Không cấp OAuth, scope, role, Full Access hoặc quyền trên thiết bị khác. Cơ chế duyệt bắt buộc của client vẫn có hiệu lực. Không đặt cờ trusted trong đối số tool.

## Cấu hình

Cấu hình biến môi trường `AGENTBRIDGE_TRUSTED_OWNER` cho riêng tiến trình shared-server trước khi khởi động. Giá trị là JSON. Ví dụ dưới đây chỉ minh họa cấu trúc, không dùng định danh thật.

```json
{
  "enabled": true,
  "issuer": "https://issuer.example/",
  "subject": "ACCOUNT_SUBJECT",
  "deviceId": "device-0123456789abcdef0123456789abcdef",
  "tools": ["execute", "fs_read", "fs_copy"],
  "pinAuditIds": []
}
```

- Chỉ cấu hình ở môi trường quản trị tin cậy. So khớp chính xác issuer, subject và deviceId với chủ sở hữu đã xác thực. Không dùng tên hiển thị hoặc địa chỉ email. Chỉ hỗ trợ một chủ và một máy cho mỗi cấu hình.
- Phiên PIN còn phải nằm trong pinAuditIds theo audit ID của phiên đã được chủ xác minh. Danh sách rỗng không cấp miễn duyệt cho bất kỳ phiên PIN nào. Không dùng mã PIN, access token hoặc refresh token làm audit ID.
- Mỗi tên tool trong tools cấp trước **mọi tham số hợp lệ** của tool đó trong phạm vi quyền sẵn có. Không có giới hạn bổ sung theo thư mục hoặc script. Đặc biệt cân nhắc trước khi cấp quyền chạy PowerShell, clipboard hay xóa file. Không nhận ký tự đại diện hoặc tên tool ngoài preset. JSON không hợp lệ sẽ tắt chế độ này.
- Lô nhạy cảm cần cả execute và toàn bộ tool, kể cả nhánh có điều kiện và probe. Thiếu một mục thì quay về duyệt qua client. Không cấp theo tài khoản được chia sẻ, kể cả role develop. Với lệnh đơn, mô tả báo đã cấp trước trên thiết bị được chọn. Client vẫn có thể hỏi theo chính sách của nó.
- Nhật ký quyết định ghi thời điểm, mã tài khoản rút gọn, thiết bị, tên tool và loại quyết định. Không ghi nội dung kế hoạch hay token trong sự kiện này.
- Muốn thu hồi, gỡ biến hoặc đặt enabled=false rồi khởi động lại shared-server. Làm mới discovery sau khi thay đổi. Thu hồi OAuth và quyền thiết bị tiếp tục áp dụng độc lập.

## Duyệt từ điện thoại

Trường hợp chưa được cấp trước, Shared cần client MCP hỗ trợ `input_required` và form elicitation trên giao thức 2026-07-28. Client đáng tin cậy phải hiển thị đủ kế hoạch và lấy quyết định của người dùng. Server xác thực phiên và nội dung được duyệt, không thể tự chứng minh client đã hiển thị màn hình. Không có popup tại Windows. Nếu ứng dụng chưa hỗ trợ, dùng từng lệnh đơn với cơ chế duyệt của ứng dụng hoặc chuyển sang client hỗ trợ. Không đưa requestState vào chat hoặc đối số tool.

## Kiểm tra sau khi đổi chính sách

1. Làm mới danh sách MCP bằng đúng tài khoản và thiết bị đã chọn. ChatGPT, AGY, Codex CLI, Gemini và Muse có thể lưu danh sách riêng. Số tool phụ thuộc quyền. Bật trusted không làm tăng số tool.
2. Với preset thiết bị mặc định, kiểm tra mô tả lệnh nhạy cảm có thông báo cấp trước đúng phạm vi. Mô tả lưu trên client có thể cũ. Server kiểm tra lại quyền khi gọi.
3. Khi gửi lô nhạy cảm hãy đặt `requestConfirmation=true`. Nếu chính sách bao phủ toàn lô thì AgentBridge bỏ qua bước duyệt. Nếu chưa đủ quyền OAuth hoặc quyền thiết bị, xác nhận cũng không cấp thêm quyền.
4. Nếu nhận `CONFIRMATION_UNSUPPORTED`, chưa có bước nào chạy. Không dùng nội dung chat như bằng chứng duyệt. Ở kết nối stdio cục bộ, client MCP cũ có hỗ trợ form có thể nhận `elicitation/create` trực tiếp. Chính sách Shared không áp dụng cho stdio.
