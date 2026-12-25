# OAuth bằng PIN trên Windows — bản Debug

Tính năng này mặc định tắt. Gateway hiện có tiếp tục dùng Auth0 tại `/mcp`. Khi bật, Rust phục vụ thêm `/pin/mcp` cho đúng một thiết bị đã pairing. PIN cấp quyền xem và điều khiển desktop của thiết bị đó. Chỉ bật trên gateway thuộc cùng người quản trị với máy đích, trong phiên Windows tương tác đáng tin cậy.

## Cấu hình thử nghiệm độc lập

1. Build bằng `cargo build --locked --bin agentbridge`. Dùng gateway Debug với địa chỉ HTTPS, cổng loopback và đường dẫn `SharedGateway__DeviceStorePath` riêng. Gateway vẫn cần cấu hình Auth0 bình thường. Không mở kho pairing production bằng tiến trình thứ hai.
2. Dùng pairing hiện có của môi trường thử. Bật [desktop-only](shared-desktop-only.md) cho đúng thiết bị. Nếu dùng chế độ setup, thiết bị phải được Full Access cục bộ. Chỉ đặt `AGENTBRIDGE_PIN_DEVICE` bằng ID thiết bị cho tiến trình thử. Không dùng biến môi trường toàn máy.
3. Khi khởi động, panel Win32 **AgentBridge | ChatGPT PIN** phải xuất hiện. Nếu cấu hình không hợp lệ, kho DPAPI không giải mã được hoặc panel không khởi tạo được, gateway bỏ qua luồng PIN và vẫn phục vụ Auth0.
4. Trên Plus cá nhân dùng app dev OAuth riêng, đường dẫn `/pin/mcp`, đăng ký động DCR. Không sửa app Shared. Đối chiếu mã yêu cầu trên trình duyệt và trên DINER, chỉ bấm **Copy PIN** cho yêu cầu vừa tạo. Dán PIN vào trang phê duyệt đúng HTTPS origin. Không đưa PIN vào cuộc trò chuyện.

## Thời hạn và thu hồi

| Thành phần | Quy tắc |
|---|---|
| PIN | 8 chữ số, 120 giây, 5 lần thử, một yêu cầu chờ tại một thời điểm |
| Mã ủy quyền | 60 giây, dùng một lần, PKCE S256, ràng buộc client và callback ChatGPT |
| Access token | 3.600 giây hoặc phần thời gian ngắn hơn còn lại của phiên |
| Refresh token | Đổi sau mỗi lần dùng, hạn tuyệt đối 30 ngày tính từ lần cấp đầu, tối đa 2.048 lần đổi |
| Dùng lại refresh token | Thu hồi cả phiên, gồm cả token mới vừa cấp. Client cần tuần tự hóa việc refresh |
| Thu hồi | POST `/pin/revoke` với thông tin client và token, hoặc nút **Revoke all PIN sessions** cho toàn bộ phiên PIN trên thiết bị |

Nút **Deny request** hủy yêu cầu chờ. Đóng cửa sổ chỉ thu nhỏ panel. Nút Copy yêu cầu Windows loại nội dung khỏi lịch sử và đồng bộ clipboard. PIN có thể còn trong clipboard hiện tại sau khi hết hạn. Bảo vệ cửa sổ khỏi chụp màn hình không bảo vệ khỏi phần mềm có quyền đọc giao diện trên máy. Chỉ dùng trên desktop tin cậy.

Server lưu giá trị băm của token và client secret trong `<deviceId>.pin.dpapi` cạnh kho pairing. Dữ liệu được bảo vệ bằng Windows DPAPI theo tài khoản Windows và ghi thay thế nguyên tử. PIN và mã ủy quyền chỉ nằm trong bộ nhớ. Không sao chép hoặc phục hồi kho token cũ để tránh khôi phục phiên đã thu hồi. ChatGPT quản lý bản token phía client. Cần tắt ghi nội dung yêu cầu, phản hồi và header xác thực trên proxy thử nghiệm.

PIN không cho phép pairing mới, thay đổi quyền, truy cập file hay chuyển thiết bị. Danh mục 27 tool có [autoScreenshot](dev-capture.md) trên 11 thao tác. Quyền được kiểm tra mỗi lần gọi. Thu hồi ngăn yêu cầu mới, không hoàn tác thao tác đã thực thi.

## Xác minh ChatGPT tự refresh

1. Ghi nhận sự kiện `PIN OAuth token issued` có `generation=0` rồi gọi `device_list`. Ghi lại giá trị audit ngẫu nhiên, không thu thập mã, PIN hay token.
2. Giữ nguyên app, pairing, gateway và tài khoản. Sau hơn một giờ, gọi lại `device_list` và thử `window_focus` với `autoScreenshot=window` trên cửa sổ synthetic. Không tự gửi yêu cầu đổi token.
3. Chỉ tính đạt khi cùng audit có lần cấp với generation tăng và yêu cầu MCP thành công dùng generation đó, không xuất hiện yêu cầu PIN mới. Kiểm tra kết quả tool trong Plus. Nếu không có sự kiện đổi token hoặc có màn hình đăng nhập mới, ghi lại tình huống và thời điểm.
4. Thử thu hồi bằng panel. Kiểm tra token cũ không còn truy cập được. Xác minh độc lập kết nối Auth0 ban đầu.

## Kiểm thử nội bộ

```powershell
cargo check --locked --tests
cargo test --locked --bin agentbridge -- shared:: shared_auth:: shared_store:: desktop::feedback
cargo test --locked --bin agentbridge pin_windows_panel -- --ignored --test-threads=1
```

Bài thử loopback dùng pairing giả lập trong thư mục tạm và đặt thời điểm hết hạn vào quá khứ. Bài thử giao diện tạo cửa sổ Win32 thật, kiểm tra vị trí nút và chuyển nội dung PIN vào bộ nhận thử. Các bài này không thể chứng minh hành vi tự refresh của ChatGPT.
