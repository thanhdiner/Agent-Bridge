# AgentBridge Frame Lab

Prototype độc lập trên Windows. Chỉ sinh thẻ ngẫu nhiên và thao tác trên trang thử nghiệm Chrome/Edge riêng, offline. Không cài plugin, không đọc hồ sơ ghép máy, không kết nối agent thật, không mở tunnel. Không có quyền điều khiển desktop qua các tool thử nghiệm.

## Chạy bản Windows

Giải nén toàn bộ gói, giữ thư mục `_internal` cùng cấp với FrameLab.exe trong thư mục FrameLab. Từ PowerShell tại thư mục đã giải nén chạy

~~~powershell
.\FrameLab\FrameLab.exe --hold 20 --interval 1 --log events.jsonl
~~~

MCP Streamable HTTP ở `http://127.0.0.1:18763/mcp`. Dừng bằng Ctrl+C. Có thể đổi cổng bằng `--port`, đổi đường dẫn bằng `--path` và chọn Edge bằng `--browser msedge`. Server dùng font Consolas của Windows. Không có xác thực, chỉ dùng loopback. Không đưa trực tiếp lên Internet. Để thử plugin thật, cần host ChatGPT đã đăng nhập có quyền custom MCP và một kết nối thử nghiệm cô lập có kiểm soát truy cập. Không trỏ vào URL AgentBridge đang chạy.

## Giao thức

Mỗi phép thử dùng một run ID mới gồm 8–48 chữ/số. Mã ngẫu nhiên chỉ được vẽ vào PNG ở chế độ image. Không gửi đáp án chuẩn qua URL, metadata chữ hay kết quả cuối của stream. Server chỉ lưu đáp án trong RAM 5 phút, chấp nhận một lần đoán cho mỗi run. Log ghi mã đã nộp sau khi client gửi, thời gian và kết quả. Dùng run riêng cho từng client. Trong bản demo, ai biết run ID có thể giành lượt ACK.

| Tool | Dữ liệu và tiêu chí |
|---|---|
| lab_stream | run, mode=image hoặc text. Tạo 3 progress rồi chờ hold giây sau frame thứ ba, trả END. Phải có progressToken do client cấp. PNG nằm trong params._meta["frame-lab.local/image"], là trường thử nghiệm ngoài ngữ nghĩa chuẩn của progress. |
| lab_ack | run, codes là mảng mã theo thứ tự. Kiểm tra correct và beforeFinal. Cần đối chiếu cả timestamp ACK và final. |
| lab_widget | run. 3 ảnh chỉ có trong _meta.frames. Widget gửi ảnh đầu tự động, nút Next image gửi từng ảnh còn lại qua ui/update-model-context. |
| lab_observe | run. Khởi tạo một trang giả lập offline, thay đổi trạng thái 3 lần, chụp PNG từng bước, trả 3 image block cuối. |
| lab_action | run. Bấm Reveal trong trang thử nghiệm, chờ trạng thái disabled, tự chụp và trả 1 PNG cùng tool result. |

Mỗi tool nguồn dùng một tools/call. Kiểm tra mã bằng lab_ack thêm một tools/call. Không tính initialize, resources/read, callback progress, click widget hay thao tác chuyển ảnh vào Codex là cuộc gọi MCP tool. Đếm thực tế từ event=call của server. Thời gian dùng perf_counter riêng từng tiến trình, không trừ đồng hồ client với server. Thời điểm final được ghi trước khi ghi phản hồi. Đối chiếu client.jsonl để kiểm tra client nhận được END.

## Chạy lại các đối chứng

Dùng Python 3.12 trong môi trường ảo mới ở thư mục source. Khi chạy gói ZIP, source nằm trong thư mục source. Dùng Chrome đã cài trên Windows. Để xem kết quả server và client cùng nơi, dùng cùng thư mục làm việc hoặc chỉ định --out và --log thích hợp.

~~~powershell
python -m pip install -r requirements.txt
npm ci --ignore-scripts
.\node_modules\.bin\esbuild.cmd app_host.js --bundle --outfile=bridge.js --platform=browser
python probe.py no_token MissingTest01
python probe.py widget WidgetTest01 --bridge bridge.js
python probe.py observe ObserveTest01
python probe.py action ActionTest01
python sdk_check.py
node sdk_check.cjs StreamTest01
~~~

Trong khi stream vẫn mở, xem các file `evidence/StreamTest01/1.png`, `2.png`, `3.png` bằng client đa phương thức độc lập. Ở terminal khác, thay ba giá trị mẫu bằng mã đọc được rồi chạy

~~~powershell
python probe.py ack StreamTest01 ABCDEF BCDEFG CDEFGH
~~~

Thử `python probe.py stream StreamTest02` để dùng client SSE thô. Dùng `text` thay `stream` cho đối chứng chữ. Chạy `probe.py widget` không có --bridge dùng host mô phỏng. Có --bridge dùng AppBridge SDK thực trong iframe sandbox ở Chrome headless. Host chẩn đoán lưu cả ba lần cập nhật để kiểm tra, không suy ra host thật tích lũy context. SDK Python chỉ kiểm tra payload được cung cấp cho progress_callback công khai.

## Build

~~~powershell
.\build.ps1 -Python (Get-Command python).Source -Destination "$env:TEMP\FrameLab-build"
~~~

Chọn thư mục đích mới. Build dùng PyInstaller onedir. Không dùng Cargo hay thay đổi cấu hình của bản cài AgentBridge. File report.py dựng lại báo cáo cho các run ID của phiên DINER, chạy trong thư mục có events.jsonl, sdk.log và evidence.

## Kiểm thử ChatGPT thường và Live khi có plugin riêng

Tắt chia sẻ màn hình/camera, không đưa ảnh hoặc mã vào prompt. Dùng hội thoại mới cho mỗi biến thể. Chỉ chấp nhận bằng chứng khi có log tools/call và đáp án đúng từ tài khoản đang thử, không có client khác ACK hộ. Mẫu yêu cầu

> Gọi lab_stream một lần với mode image và run ngẫu nhiên 12 ký tự. Nếu nhận được ba ảnh trong lúc chờ, lập tức gọi lab_ack cùng run với ba mã theo thứ tự trước END. Không đoán, không đọc file, không dùng công cụ khác.

Thử cùng hướng dẫn với mode text để loại trừ hạn chế gọi đồng thời. Nếu không có progressToken, ghi nhận không hỗ trợ phép thử đó. Với widget, chuyển ảnh, hỏi mã hiện tại bằng lượt thoại mới, không yêu cầu gọi tool mới. So sánh transcript từng lượt với đáp án gửi lab_ack cuối thử nghiệm. Không coi preview, phản hồi JSON-RPC rỗng hoặc việc client nhận một gói SSE là bằng chứng model đọc được ảnh. Với observe và action, yêu cầu đọc mã từ kết quả tool, chỉ dùng ACK để chấm sau đó.
