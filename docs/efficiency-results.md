# Đo AgentBridge trên Windows, 25/12/2026

Môi trường test Cargo debug, feature dev-execution. Gọi trực tiếp Agent::execute trên máy, không gửi dữ liệu màn hình ra mạng. Thời gian desktop gồm kiểm tra yêu cầu, gọi tool, tạo và serialize CallToolResult. Dung lượng là byte JSON kết quả MCP (ảnh dạng Base64), không phải số token, không gồm vỏ RPC, middleware, đường truyền hay thời gian model. Các phép đo so sánh tùy chọn trên cùng bản test. Không thay binary Shared đang chạy.

## Vòng kiểm tra

Trung vị 5 lần. Danh sách cửa sổ, UIA Antigravity giới hạn độ sâu 12, sau đó lấy ảnh.

| Cấu hình | Byte | ms |
|---|---:|---:|
| Liệt kê đủ, cây lồng, ảnh 1920 × 1080 | 532766 | 1334,641 |
| Lọc processName, cây compact, refresh=true, vùng 800 × 450 | 142790 | 185,355 |
| Cùng vùng không đổi, cache 3 giây, ifFrameHash | 7290 | 41,367 |

Giảm 73,2% và 98,6% byte tương ứng. Thời gian giảm 86,1% và 96,9%. Chỉ so sánh khi cần đúng vùng này. Crop bỏ thông tin bên ngoài, cache có thể cũ và unchanged yêu cầu client đã giữ ảnh. Không suy rộng ra mọi loại UI.

## Từng thao tác desktop

Một lần làm nóng, 5 lần đo. Cây bị giới hạn theo độ sâu, cả hai chế độ cùng duyệt 34 node trong lượt làm nóng, compact giữ 24. Các danh sách và pixel trên desktop có thể thay đổi giữa các lượt.

| Ca | Byte | ms |
|---|---:|---:|
| window_list / 10 cửa sổ | 7618 | 45,317 |
| compact / 10 cửa sổ | 5148 | 44,384 |
| compact + lọc Antigravity | 718 | 43,392 |
| ui_tree lồng | 14794 | 62,344 |
| ui_tree compact | 5734 | 40,125 |
| Trang 20 node đầu | 5070 | 32,308 |
| window_list cache trúng | 5214 | 0,491 |
| ui_tree cache trúng | 5800 | 0,550 |
| wait_for nút đã có | 1130 | 33,076 |
| Desktop 1920 × 1080 PNG | 510354 | 1217,538 |
| Desktop thu nhỏ 1280 × 720 | 656494 | 144,994 |
| window_screenshot vùng 480 × 240 compact | 58824 | 40,158 |
| screen_screenshot vùng 800 × 450 compact | 136202 | 82,891 |
| Cùng vùng thu nhỏ 640 × 360 compact | 146340 | 75,510 |
| Cùng khung 640 × 360, ifFrameHash trùng | 696 | 45,028 |
| 800 × 450 PNG màu không so hash | 136664 | 44,327 |
| Cùng vùng PNG xám | 50730 | 34,484 |
| Cùng vùng chỉ OCR, 330 ký tự ở lần đầu | 1878 | 41,035 |
| Cùng vùng khởi tạo diff | 138554 | 103,667 |

Đã kiểm tra bypass, hết hạn và tách chủ thể cache, wait_for cửa sổ, UIA và timeout. Chưa đánh giá tỷ lệ nhận dạng chính xác OCR. Kích thước và thời gian PNG phụ thuộc bộ lọc và độ phức tạp pixel, giảm chiều rộng có lúc làm ảnh lớn hơn.

Ảnh thử tổng hợp 800 × 450 thêm một đường ngang. Ảnh đầy đủ 7919 byte PNG trong 23,99 ms. Patch 300 × 75 còn 1485 byte PNG trong 34,80 ms kèm chuỗi tiles 832 byte trước đóng gói. Tạo mã vùng lần đầu mất 38,70 ms. Đã kiểm tra thay đổi một pixel, đổi ngữ cảnh và vị trí patch. Đây là phép thử đơn lẻ, không đo thay đổi màn hình người dùng hay quá trình ghép của một client bên ngoài.

## Discovery, thống kê và HTTP

| Phép đo | Byte | ms |
|---|---:|---:|
| Danh sách schema native đầy đủ | 47332 | 2,574 |
| Danh sách brief | 11021 | 0,665 |
| Chỉ schema ui_tree | 1086 | 0,071 |
| Báo cáo 24 bộ đếm tổng hợp giả lập | 5250 | 0,465 |
| Tóm tắt một dòng | 220 | 0,014 |
| HTTP loopback mở lại từng request | 35496 | 1,994 |
| HTTP tái sử dụng kết nối | 35496 | 0,619 |
| HTTP tái sử dụng và nén gzip | 4985 | 2,193 |

Danh mục thử là serialization native trong bộ test, không phải danh mục từng tài khoản. Đo 11 lần cho danh mục và thống kê. HTTP đo 7 lần với body JSON schema cố định trên server loopback, không gọi tool desktop qua HTTP. Gzip giảm 86,0% byte nhưng chậm hơn trên loopback. Test kiểm tra giải nén đúng nội dung, 16 slot, kết nối thứ 17 phải chờ, deadline và cấp lại slot. Dùng deadline ngắn để mô phỏng hết hạn, không chạy soak một giờ hay đo Cloudflare.

Đã kiểm tra trần 1024 byte trả RESPONSE_LIMIT thay vì chuyển nội dung 8000 ký tự, tách bộ đếm, cleanup ảnh tạm bằng TTL 30 ms trong thư mục test và xoay log bằng deadline giả lập. Đây là kiểm tra chức năng, không phải đo tốc độ tăng log SSD hay tiết kiệm theo ngày.

## Chạy lại

- cargo check --locked và cargo check --locked --features dev-execution.
- cargo test --locked --features dev-execution --bin agentbridge -- compact_ efficiency delta_pixel http_limits:: lifecycle:: discovery_contract --nocapture --test-threads=1
- Chọn cửa sổ Antigravity không thu nhỏ, có nút ở độ sâu tối đa 12, đặt AB_TEST_AGY_HWND và AB_TEST_AGY_PID. Dùng desktop ổn định, không để dữ liệu nhạy cảm trong vùng đo.
- cargo test --locked --features dev-execution --bin agentbridge -- --ignored compact_direct_benchmark efficiency_desktop_bench efficiency_round_trip --nocapture --test-threads=1
