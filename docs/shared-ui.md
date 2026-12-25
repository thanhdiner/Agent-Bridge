# Shared CF trên Windows

ChatGPT dùng OAuth trên `/mcp`. Antigravity, Codex CLI, Gemini và Muse dùng `/pin/mcp` với callback và phiên riêng. Khi đổi bản server, làm mới danh sách tool ở từng client. Không sao chép token giữa các client. Quyền desktop có 30 tool, owner-dev có 55. Khi bật thêm `execute` và đủ quyền, danh mục MCP có 56 tool. [Discovery gọn, cache, OCR, wait_for và agent_stats](efficiency.md) mô tả cách yêu cầu thêm agent_stats ở lớp MCP. Xem [phiên kiểm tra UI](ui-sessions.md) để tự đóng menu sau khi kiểm tra. Endpoint pairing chỉ đếm các tool native.

## Dùng UI Automation

Lấy `windowHandle` và `processId` mới từ `window_list`. Truyền PID này vào `expectedProcessId`. Ví dụ dưới đây dùng số minh họa.

| Tool | Cách dùng |
| --- | --- |
| `ui_tree` | Đọc `root` có tên, loại, automationId, bounds vật lý và trạng thái enabled. Mặc định sâu 6, tối đa 500 node nếu không chỉ định. Kiểm tra truncated. |
| `ui_find` | Lọc bằng automationId, name, nameContains hoặc controlType. Dùng count, matches, found và absent. Kết quả giới hạn độ sâu và số node. |
| `ui_click` | Lặp lại đúng bộ lọc với occurrenceIndex tính từ 0. Dùng pattern UIA. Kiểm tra lại trạng thái sau thao tác. |
| `ui_set_value` | Bộ lọc như ui_click, thêm value và append nếu cần. Từ chối ô mật khẩu. Không đưa bí mật vào đối số. |
| `window_resize` | Bắt buộc HWND, expectedProcessId, x, y, width, height theo pixel màn hình. Dùng chung xử lý window_move, khôi phục và xác minh bounds. |

Nếu app không cung cấp UIA, dùng ảnh cửa sổ rồi `mouse_move` hoặc `screen_click` với đúng HWND và PID. Chỉ dùng occurrenceIndex khi thứ tự vẫn ổn định. Với các phần tử sâu, chỉ định maxDepth tối đa 16 trong ui_find.

## Chờ điều kiện sau một bước execute

```json
{
  "steps": [
    {
      "id": "open",
      "tool": "ui_click",
      "args": {"windowHandle": "0x123", "expectedProcessId": 321, "automationId": "openButton"},
      "timeoutMs": 5000,
      "wait": {
        "mode": "until",
        "probe": {"tool": "ui_find", "args": {"windowHandle": "0x123", "expectedProcessId": 321, "controlType": "Edit"}},
        "pointer": "/found",
        "equals": true
      }
    }
  ]
}
```

Dùng `/absent` bằng true để chờ không còn kết quả. Tìm kiếm bị cắt sẽ không khẳng định vắng mặt. Bước chờ không tự chạy lại thao tác trước đó. Tool `ui_wait` cũ vẫn nằm trong bản đầy đủ.

## Clipboard của owner-dev

Chỉ thao tác sau khi người dùng đồng ý. Gọi `clipboard_read` với `{}` để lấy metadata. Đọc nội dung bằng `{"includeText":true,"expectedSequence":42,"maxCharacters":2048}`. Ghi bằng `clipboard_write` với `{"expectedSequence":42,"text":"Nội dung thử"}`. Thay 42 bằng sequence thực tế. Nếu clipboard đã đổi, kiểm tra lại trước khi tiếp tục.

Không truyền mật khẩu, PIN, mã OTP, khóa hoặc thông tin cá nhân. Bộ lọc dùng dấu hiệu định dạng và mẫu văn bản, có thể bỏ sót hoặc chặn nhầm. Kiểm tra toàn bộ chuỗi trước khi cắt. Ghi tối đa 16.384 đơn vị UTF-16, yêu cầu Windows loại khỏi giám sát clipboard. Nội dung có cờ bảo vệ sẽ bị từ chối đọc lại hoặc ghi đè, kể cả sau khi tool vừa ghi. Không tự gỡ cờ hoặc chuyển sang tool khác để vượt kiểm tra. Trong [execute](execution-dev.md), dùng requestConfirmation=true và duyệt cả lô trong client từ xa nếu chưa được cấp trước. Truyền trực tiếp sequence đã kiểm tra trước đó. Không dùng clipboard trong nhóm song song hoặc làm probe.

## Nguồn triển khai

Lịch sử C# có ui_tree (2bb5d3c), ui_click và window_move (f48af87), ui_set_value (e340db2), ui_find (24d07d5), clipboard_get/set (112d455). Rust đã có các bộ xử lý tương ứng. Shared tái sử dụng UIA và window_move, giữ tên đầy đủ cũ ngoài preset và dùng hai lệnh clipboard có kiểm tra bổ sung.

## Duyệt một lần cho toàn bộ lô

Trong bản có tính năng này, đặt `requestConfirmation: true` ở cấp ngoài cùng của `execute`. Client MCP hiển thị toàn bộ các bước và nhánh điều kiện nếu chưa có [ủy quyền cụ thể](owner-trusted.md). Không có popup duyệt tại máy đích. Khi bị từ chối, mất quyền hoặc hết hạn, không tự thử lại.

- Áp dụng chính sách duyệt với `powershell_exec`, `powershell_exec_visible`, `powershell_start`, `fs_copy`, `fs_move`, `fs_delete`, `fs_rmdir`, `clipboard_read` và `clipboard_write`.
- Mã duyệt một lần hết hạn sau 120 giây, tách khỏi hạn chạy của lô. Nội dung duyệt tối đa 2.400 đơn vị UTF-16. Không đưa bí mật vào script hay thông số.
- Với lô có duyệt, ghi rõ tham số thao tác thay đổi dữ liệu và clipboard. Riêng hủy tác vụ PowerShell có thể tham chiếu đúng sessionId do bước start trước đó trả về. Gọi device_list riêng trước khi duyệt.
- Mỗi nhóm song song tối đa bốn bước đọc độc lập. Không dùng điều kiện, tham chiếu hoặc wait trong nhóm. Chuột, phím, clipboard, thay đổi cửa sổ, ghi tệp và chạy PowerShell luôn đi theo thứ tự. Sau powershell_start chỉ dùng status hoặc cancel. Dùng powershell_exec nếu bước tiếp theo cần kết quả script hoàn tất.
- Quyền được kiểm tra riêng cho từng tool, kể cả probe. Nếu lỗi ở giữa, các bước đã chạy không tự hoàn tác. Xem [ví dụ và giới hạn](execution-dev.md).
