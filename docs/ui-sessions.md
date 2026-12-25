# Phiên kiểm tra UI trên Windows

Phiên dành cho thao tác kiểm tra ngắn. Giữ cùng thiết bị và phiên xác thực. Shared cần cả quyền đọc và điều khiển desktop. Các guard hiện có vẫn áp dụng. Mỗi Agent chỉ nhận một phiên UI đang hoạt động. Không dùng chung với `inputSession` giữ phím/chuột hoặc chuyển UUID vào batch.

## Batch tự khôi phục từ RC5

Gọi `execute` một lần. Ví dụ bên dưới dùng HWND, PID và tọa độ minh họa. Tra lại bằng `window_list` và `ui_find` trước khi thao tác.

```json
{"uiSession":true,"steps":[
  {"id":"focus","tool":"window_focus","args":{"windowHandle":"0x1234"}},
  {"id":"model","tool":"screen_click","args":{"expectedForegroundWindowHandle":"0x1234","expectedProcessId":123,"x":147,"y":979},
   "wait":{"mode":"until","probe":{"tool":"ui_find","args":{"windowHandle":"0x1234","expectedProcessId":123,"controlType":"Menu","maxDepth":16}},"pointer":"/found","equals":true}},
  {"id":"usage","tool":"mouse_move","args":{"expectedForegroundWindowHandle":"0x1234","expectedProcessId":123,"x":222,"y":888}}
]}
```

Mặc định `uiSession:false` giữ cách chạy cũ. Khi bật, chỉ dùng các thao tác có theo dõi bên dưới, lệnh đọc desktop và `device_status` trên Shared. Cần ít nhất một thao tác theo dõi. Tối đa 32 bước tuần tự, timeout mặc định 30 giây, tối đa 55 giây. Hai lệnh điều khiển phiên cũng phải được cấp quyền và được tính vào `calls`. Không tự chụp ảnh. Kiểm tra `ok`, `steps`, `restore.snapshotMatched`, `restore.popupChecks` và `restore.drift`. Khi bị hủy hoặc mất kết nối, bộ hẹn giờ vẫn thử khôi phục sau timeout phiên bằng timeout batch cộng 5 giây kể từ lúc mở phiên.

Shared chỉ thử lại khi `UI_SESSION_BUSY` và `started:false`, tối đa 3 lần sau 250, 500, 750 ms trong ngân sách còn lại. Khi vẫn bận hãy đợi theo `retryAfterMs` và kiểm tra lại màn hình. Với `UI_CHANGED` hoặc mất phản hồi, không lặp lại batch mù quáng. Chờ người dùng thao tác xong, đọc lại trạng thái, lập yêu cầu mới nếu cần. Guard có thể để nguyên menu nếu desktop đã thay đổi. Muốn giữ thay đổi hoặc khôi phục một phần, dùng phiên thủ công.

## Ví dụ

1. Gọi `session_begin` với `{"timeoutMs":30000,"maxSteps":8}`. Lưu trường `uiSession` (UUID). Kết quả còn có foreground (windowHandle, processId), cursor [x,y], nativeMenu, popupCount, selectedTabs và giới hạn áp dụng. null nghĩa là không đo được.
2. Gọi `window_focus` với `{"windowHandle":"0x1234","uiSession":"<UUID>"}`. Dùng HWND thật từ danh sách cửa sổ. Dùng `ui_find` để xác định nút, sau đó gọi `screen_click` với `{"uiSession":"<UUID>","expectedForegroundWindowHandle":"0x1234","expectedProcessId":123,"x":100,"y":200}` sau khi thay đúng PID và tọa độ. Kiểm tra menu bằng `ui_find`.
3. Trong finally gọi `session_end` với `{"uiSession":"<UUID>","restore":"full"}`. Chỉ coi full đã khớp snapshot khi `snapshotMatched` là true.

Các lệnh nhận `uiSession` tùy chọn gồm `window_focus`, `mouse_move`, `screen_click`, `screen_double_click`, `screen_right_click`, `window_click`, `ui_click`, `ui_hotkey`. Khi gắn ID, mặc định không chụp ảnh. Chỉ yêu cầu autoScreenshot nếu cần và được cấp quyền. Không cần gắn ID vào lệnh đọc. Thao tác ngoài phiên có thể khiến agent ngừng khôi phục để bảo vệ người đang dùng máy.

## Giới hạn và kết quả

- timeoutMs từ 5.000 đến 60.000, mặc định 30.000. Tính từ snapshot, không gia hạn. Agent trên Windows tự chạy full khi hết hạn dù client ngắt. Nếu thao tác đang chạy, chờ thao tác đó xong. Nếu chính tiến trình Agent bị kill hoặc máy mất điện, dữ liệu RAM mất và không thể khôi phục.
- maxSteps từ 1 đến 64, mặc định 32. Lệnh đã bắt đầu có thể chiếm một bước kể cả khi báo lỗi vì UI có thể đã đổi. Vượt mức bị từ chối trước khi thao tác.
- full (mặc định) duyệt ngược lịch sử. Agent gộp những lớp popup mở liên tiếp trên cùng cửa sổ. Trước mỗi ESC, agent đối chiếu HWND, PID, thread, đầu vào, tab, tiêu đề và định danh các lớp. Chỉ đóng lớp mới đã ghi nhận khi các lớp có sẵn vẫn còn. Sau mỗi ESC, agent đọc lại UIA và menu Windows, dừng khi khớp mốc trước thao tác. Giới hạn 8 ESC cho toàn phiên. Nếu menu giữ nguyên định danh, chỉ thử lại một lần liên tiếp. Khi mất định danh, xuất hiện popup lạ hoặc có thao tác bên ngoài, agent ngừng gửi ESC. Khôi phục tab qua UI Automation SelectionItem khi xác định duy nhất tab gốc. Kiểm tra lại cửa sổ, focus, chuột và metadata. Có thể bỏ qua khi đầu vào đổi, đang giữ phím hoặc cửa sổ mất. Không tự mở lại popup có sẵn đã bị đóng.
- `{"uiSession":"<UUID>","restore":"partial","parts":["popups","cursor"]}` chỉ áp dụng các phần chỉ định. parts là tập con khác rỗng, không lặp của popups, tabs, focus, cursor. drift vẫn so với trạng thái ban đầu, kể cả phần chủ động giữ lại.
- `{"uiSession":"<UUID>","restore":"none"}` kết thúc và giữ nguyên UI, kept=true, không đo lại. Không truyền parts cho none/full.
- `popupRounds` là số ESC đã gửi. `popupChecks` ghi HWND, số popup UIA trước và sau từng ESC, trạng thái menu Windows và `matchedBaseline` cho nhóm thao tác. `popupDrift` ghi số dự kiến và thực tế theo cửa sổ nếu còn lệch. Hai số bằng nhau vẫn có thể lệch định danh.
- `focusMatched`, `cursorMatched` và `snapshotMatched` là kết quả đo cuối. `snapshotMatched` chỉ true khi không còn drift, skipped hoặc unverified. Với partial, các khác biệt chủ động giữ lại cũng được báo. Với none, các trường xác minh không được trả về.
- steps đếm thao tác đã theo dõi. restored liệt kê thao tác khôi phục đã gửi, skipped cho biết phần bỏ qua, drift cho biết khác biệt đo được, unverified báo nguồn không đọc được. Không suy luận từ drift rỗng rằng mọi trạng thái riêng trong ứng dụng đều giống hệt.
- Snapshot và lịch sử nằm trong RAM. Chỉ lưu định danh cửa sổ/tab/menu, dấu thời gian input, tọa độ và băm tiêu đề. Khi tên hội thoại hiện trên tiêu đề, thay đổi được báo qua titleOrConversation. Không tự chọn lại hội thoại không có định danh tab UIA. Menu vẽ riêng hoặc xuất hiện chậm có thể không được nhận diện. Không hoàn tác nội dung, gửi tin, đổi model, clipboard, file hay tác dụng phụ của phím tắt. Không ghi nhật ký phiên xuống đĩa. Audit quyền sẵn có vẫn áp dụng.

## Kiểm thử trực tiếp

Mở hội thoại Antigravity đang rảnh, để menu đóng, đặt AB_TEST_AGY_HWND và AB_TEST_AGY_PID đúng cửa sổ. Giữ chuột và phím rảnh. Chạy `cargo test --locked --features dev-execution --bin agentbridge antigravity_menu -- --ignored --test-threads=1 --nocapture`. Ca `antigravity_menu_usage_full` thực hiện session_begin → focus → di chuột → mở Model → hover View Usage → session_end full. UIA phải thấy 0 → 1 → 2 lớp khi mở và 2 → 1 → 0 khi đóng. Đọc lại độc lập sau session_end để xác minh vị trí chuột, foreground, số popup và nhãn View Usage. Ca `antigravity_menu_interrupted_drift` mô phỏng cờ phiên bị gián đoạn để kiểm tra không gửi ESC, báo lệch menu và snapshotMatched=false. Ca none/partial chỉ dọn desktop sau khi đã xác minh trạng thái giữ lại. Ca timeout ngắt định danh client và chờ timer 9 giây. Các ca này không chọn model khác hoặc gửi tin.
