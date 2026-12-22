# AgentBridge Capture Dev

Prototype riêng cho Plus cá nhân. Chưa xác minh kết nối từ ChatGPT. Không dùng Shared, không cấp quyền thao tác trên cửa sổ tùy ý. Đường dẫn dự kiến `/capture-dev/mcp` chỉ dành cho host dev trong auth.py. Không dùng lại connector Video Lab không xác thực.

## Phạm vi

- FastMCP 1.30.0, Python 3.12, Pillow 13.0.0, pywin32 312, uvicorn. Worker Windows là bản debug Rust với dev-live-preview, sao chép riêng ở artifacts/dev-capture/fixture.exe.
- OAuth DCR, PKCE S256, callback ChatGPT, quyền fixture, mã phê duyệt cục bộ dùng một lần. Chỉ chủ máy nhập mã khi tự khởi tạo kết nối. Không gửi mã vào chat. Token trong bộ nhớ 15 phút, không refresh. Dịch vụ dự kiến tự dừng sau 20 phút.
- Chỉ thử click vào giữa cửa sổ mẫu 400 × 160. Có thể cần một click kích hoạt ở góc cửa sổ. Bài thử chiếm focus và di chuyển chuột. Chỉ chạy khi desktop rảnh.
- Mã 6 ký tự được sinh sau click. Chỉ gửi các điểm ảnh PNG đã so khớp toàn bộ với mẫu. Ảnh được mã hóa PNG lại nên digest và kích thước byte do Rust trả về mô tả ảnh gốc. Không cho nhập tọa độ, PID, handle hoặc tên tool Rust tùy ý.
- So sánh từng lượt tuần tự. Chỉ một lượt chờ ACK tại một thời điểm. Giới hạn 16 lượt và một ACK cho mỗi mã. Tool capture_ack ghi kết quả đối chiếu, không ghi mã, token hay ảnh. Không chạy đồng thời hai hội thoại.

## Kiểm tra

check.py kiểm thử OAuth, discovery và ACK trong bộ nhớ bằng ASGI, không mở cổng. fixture.py gọi trực tiếp worker Rust để chạy thao tác thật trên Windows và kiểm tra ảnh. Mẫu đầu làm nóng, sau đó ba cặp. Với nhánh tách, cộng 45 ms khoảng chờ ngoài hai số đo off và snapshot. Cả hai nhánh tính cả chuẩn bị cửa sổ và kiểm tra ảnh.

## Tiêu chí khi có môi trường được phép chạy

Chỉ mở app Capture Dev, một cuộc trò chuyện mới trong Plus cá nhân. Mỗi lần thử dùng một trong hai yêu cầu sau.

1. Gọi screen_click với autoScreenshot window một lần. Nếu đọc được 6 ký tự trong PNG thì gửi bằng capture_ack đúng một lần. Nếu thiếu ảnh hoặc không chắc thì dừng. Không gọi tool khác.
2. Gọi screen_click với autoScreenshot off, sau đó window_screenshot đúng một lần. Nếu đọc được 6 ký tự trong PNG thì gửi bằng capture_ack đúng một lần. Nếu không chắc thì dừng.

Đối chiếu các sự kiện click, snapshot và ack cùng run trong artifacts/dev-capture/capture-events.jsonl. Chỉ tính PASS khi correct=true trên client thật. paintToAckMs đo từ khi vẽ mã đến lúc server nhận ACK, bao gồm xử lý ảnh, mạng, model và lượt gọi ACK. Không suy diễn thời điểm suy luận chính xác. Lặp riêng trên GPT Live nếu client cho chọn connector. Không dùng kết quả từ widget để xác nhận model đã đọc ảnh.
