# Tự cài Auth0 cho AgentBridge và ChatGPT

Hướng dẫn dành cho người chưa có tài khoản Auth0. Các bước dựa trên AgentBridge Rust RC.3 và giao diện được mô tả trong tài liệu chính thức, đối chiếu ngày 08/12/2026. Các nút **Áp dụng 60 ngày…** và **Checklist 60 ngày** thuộc bản Wizard cập nhật sau RC.3. Có thể cấu hình thủ công bằng trình duyệt với RC.3.

Bạn cần máy Windows chạy AgentBridge, một URL HTTPS ổn định dẫn tới Gateway và quyền thêm MCP tùy chỉnh trong ChatGPT web. Nếu dùng ngrok, hoàn tất bước **ngrok** trong Wizard để có URL trước. Full MCP cần workspace Business hoặc Enterprise/Edu với quyền phù hợp. Auth0 và ChatGPT có giới hạn gói riêng. [Quyền và quy trình ChatGPT](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt) · [Gói Auth0](https://auth0.com/pricing)

**Sơ đồ minh họa luồng, không phải ảnh chụp dashboard**

```text
Wizard Windows     ── sao chép URL HTTPS /mcp ──► Auth0 API Identifier
ChatGPT Plugins    ── sao chép callback ────────► Auth0 Allowed Callback URLs
Auth0 Application ── sao chép Client ID ───────► ChatGPT OAuth
ChatGPT OAuth      ── đăng nhập Auth0 ──────────► ChatGPT gọi device_pair
Wizard Windows     ◄── nhập mã xác nhận ──────── ChatGPT
```

## 1. Đăng ký và tạo tenant

1. Mở [Auth0 Signup](https://auth0.com/signup), chọn cách đăng ký của bạn và hoàn tất xác minh nếu được hỏi. Vào [Auth0 Dashboard](https://manage.auth0.com/dashboard/).
2. Nếu Auth0 đã tạo tenant khi đăng ký, chọn tenant đó trong menu tên tenant ở đầu Dashboard. Nếu chưa có, mở menu → **Create tenant**, nhập tên, chọn vùng và chọn **Create**. Tenant gom cấu hình đăng nhập của AgentBridge. Nếu có nhiều tenant, kiểm tra tên tenant trước mỗi bước.
3. Mở **Settings → General** để xem **Domain**, hoặc xem **Applications → Applications → ứng dụng → Settings → Domain** sau khi tạo ứng dụng. Dán domain vào ô **Domain/issuer Auth0** trong Wizard. Ví dụ minh họa: `https://may-thu.us.auth0.com/`. [Auth0 Tenants](https://auth0.com/docs/get-started/auth0-overview/create-tenants)
4. Trong tenant đó, chọn **Settings → Advanced → Settings**. Bật **Resource Parameter Compatibility Profile** ở chế độ **Compatibility** nếu có lựa chọn; lưu nếu Dashboard yêu cầu. Nhờ đó Auth0 dùng `resource` mà ChatGPT gửi để phát token có audience đúng. [Auth0 về lỗi audience khi dùng MCP](https://support.auth0.com/center/s/article/mcp-audience-error-with-auth0)

## 2. Tạo API và bốn quyền

1. Trong Wizard bước **Cấu hình Auth0**, chọn **Sao chép URL /mcp**. Trong Auth0 chọn **Applications → APIs → Create API**.
2. Nhập **Name** là `AgentBridge MCP`. Dán URL vào **Identifier**, ví dụ `https://may-thu.ngrok-free.app/mcp`. Giữ đúng HTTPS, hostname và đường dẫn `/mcp`, không thêm dấu `/` cuối. Chọn **Signing Algorithm → RS256 → Create**.
3. Vào tab **Permissions**, thêm từng giá trị `devices:pair`, `files:read`, `files:write`, `dev:execute` bằng **Add Permission**. Mỗi lần nhập tên và mô tả rồi thêm quyền. Wizard có nút sao chép cho từng scope.
4. Trong tab **Settings → Application Access Policy**, đặt **User-Delegated Access** thành **Per-app authorization** (yêu cầu client grant) và **Client Access** thành **No apps allowed**. Lưu. Bạn sẽ cấp quyền cho riêng ứng dụng ChatGPT sau khi tạo ứng dụng ở bước 3. Nếu API đã bật RBAC, trong **User Management → Users → người dùng → Permissions** cấp bốn quyền trực tiếp hoặc qua role phù hợp. [Ảnh Dashboard do Auth0 công bố](https://images.ctfassets.net/23aumh6u8s0i/31ad6o6kgFM3vBl6MtORRU/794fd62da50fcc2b68279a22a887339f/ApplicationAccessPolicySettings.png)
5. Quay lại Wizard, bấm **Xác nhận, lưu và chạy**, rồi **Kiểm tra kết nối** khi nút khả dụng. Nếu muốn Wizard tạo API hoặc kiểm tra cấu hình thay cho các thao tác tương ứng, dùng **Tạo API mới…** với token `create:resource_servers` hoặc **Kiểm tra API** với `read:resource_servers`. [Đăng ký API](https://auth0.com/docs/get-started/apis/register-apis) · [Auth0 Application Access Policies](https://auth0.com/blog/developers-guide-api-access-policies-auth0/)

## 3. Đăng ký ChatGPT làm OAuth client

1. Vào [ChatGPT web](https://chatgpt.com/) đúng workspace → **Plugins → + → Add custom MCP server**. Đặt tên, dán URL từ **Sao chép URL /mcp**, chọn **OAuth** và tùy chọn dùng client đã đăng ký trước nếu có. Ở giao diện cũ, vào **Workspace settings → Apps → Create**. Nếu không thấy chức năng, kiểm tra quyền **Create plugins with MCPs** với quản trị viên workspace. [Tạo và kiểm tra kết nối trong ChatGPT](https://help.openai.com/en/articles/12584461-connecting-custom-mcp-servers-in-chatgpt)
2. Sao chép chính xác **redirect URI/callback** từ phần cấu hình hoặc trang quản lý kết nối trong ChatGPT và dán vào ô **Callback từ ChatGPT** trong Wizard. ChatGPT có thể dùng dạng `https://chatgpt.com/connector/oauth/{callback_id}` hoặc URL chung `https://chatgpt.com/connector_platform_oauth_redirect`. **Tìm callback ổn định** trong Wizard chỉ là gợi ý theo issuer; luôn làm theo URL ChatGPT hiện. [Callback và PKCE của ChatGPT](https://developers.openai.com/plugins/build/auth)
3. Trong Auth0 chọn **Applications → Applications → Create Application**. Đặt tên `AgentBridge ChatGPT`, chọn **Single Page Web Applications**, rồi **Create**. Trong tab **Settings → Application URIs → Allowed Callback URLs**, dán đúng callback và **Save Changes**. Nếu muốn Wizard tạo ứng dụng, dùng **Tạo OAuth client…** với token có `create:clients` sau khi đã dán callback.
4. Trong ứng dụng, mở **Settings → Advanced Settings → Grant Types**. Giữ **Authorization Code**. Trong **Credentials**, nếu có **Application Authentication Method**, chọn **None** cho public client. ChatGPT thực hiện PKCE `S256` qua OAuth discovery; không cần tạo code verifier bằng tay hay nhập client secret vào ChatGPT. [Auth0 Authorization Code với PKCE](https://auth0.com/docs/get-started/authentication-and-authorization-flow/authorization-code-flow-with-pkce) · [OpenAI OAuth](https://developers.openai.com/plugins/build/auth)
5. Mở **Applications → APIs → AgentBridge MCP → Application Access**. Tìm hàng **AgentBridge ChatGPT**, chọn **Edit** trong **User-Delegated Access** và cấp đúng bốn scope ở bước 2. Nếu dùng Wizard, dán Client ID rồi chọn **Cấp bốn scope…** với token có `create:client_grants`. Nếu grant đã tồn tại, chỉnh grant trong Dashboard. Chọn **Settings** của ứng dụng, sao chép **Client ID** sang Wizard rồi dùng **Sao chép Client ID** để điền vào ChatGPT. [Chính sách và grant Auth0](https://auth0.com/blog/developers-guide-api-access-policies-auth0/)

## 4. Chọn người dùng và ghép máy

1. Nếu cần tài khoản đăng nhập mới cho AgentBridge, mở **Authentication → Database**, chọn database connection của tenant (thường là **Username-Password-Authentication**) → **Applications** và bật đúng ứng dụng **AgentBridge ChatGPT**. Sau đó chọn **User Management → Users → Create User**, nhập email/mật khẩu của bạn, chọn đúng database connection và bấm **Create**. Xác minh email nếu tenant yêu cầu. Nếu dùng connection đã có, vào connection đó để kiểm tra ứng dụng được bật. Đây là tài khoản người dùng dùng ở màn hình Auth0 Universal Login. [Quản lý database connection](https://auth0.com/docs/authenticate/database-connections) · [Tạo người dùng](https://auth0.com/docs/manage-users/user-accounts/create-users)
2. Quay lại ChatGPT, nhập Client ID nếu chưa điền, xác nhận cảnh báo và chọn **Create as a plugin** hoặc nút kết nối của giao diện đang dùng. Chọn **Connect/Authorize** khi được hỏi, đăng nhập bằng người dùng Auth0 vừa chọn và chấp thuận yêu cầu OAuth.
3. Wizard bước **Ghép máy** → **Tạo mã ghép**. Trong ChatGPT gọi `device_pair` với mã đó trong vòng 5 phút. Dán mã xác nhận ChatGPT trả về vào Wizard → **Xác nhận ghép máy**. Dùng `device_list` kiểm tra máy online; có thể thử đọc `hello.txt`.
4. Chọn **Bật Full Access…** trên Windows nếu muốn cấp toàn bộ tool được cấu hình. Đọc xác nhận rồi chấp thuận trên máy. Làm mới danh sách tool trong trang quản lý kết nối ChatGPT. Giữ nguyên người dùng Auth0 đã pairing khi kết nối lại.

## 5. Preset tùy chọn 60 ngày

Preset cấp Access Token tối đa cấu hình **24 giờ**, và cho phép vòng đời Refresh Token tối đa **60 ngày**. Khoảng 60 ngày chỉ có thể áp dụng nếu OAuth client thực sự yêu cầu `offline_access`, nhận refresh token và dùng nó để đổi token mới. Chưa xác minh được việc ChatGPT thực hiện đủ các bước trên cho kết nối này. [Auth0 cấp refresh token](https://auth0.com/docs/secure/tokens/refresh-tokens/get-refresh-tokens) · [OpenAI OAuth](https://developers.openai.com/plugins/build/auth)

### Cách thủ công, dùng được trên RC.3

1. **Applications → APIs → AgentBridge MCP → Settings**. Đặt **Token Expiration** thành **86400** giây và bật **Allow Offline Access** rồi lưu. Authorization Code + PKCE dùng trường **Token Expiration** chính. [Auth0 về thời hạn access token cho PKCE](https://support.auth0.com/center/s/article/How-to-use-Token-Expiration-For-Browser-Flows-Seconds-field-in-API)
2. **Applications → Applications → AgentBridge ChatGPT → Settings → Advanced Settings → Grant Types**. Bật **Refresh Token** (`refresh_token`), giữ **Authorization Code**, lưu thay đổi.
3. Trong **Settings → Refresh Token Rotation**, bật **Rotation**. Giữ **Rotation Overlap Period** đang dùng; với ứng dụng mới có thể giữ mặc định.
4. Trong **Settings → Refresh Token Expiration**, bật cả **Set Maximum Refresh Token Lifetime** và **Set Idle Refresh Token Lifetime**. Đặt mỗi trường thành **5184000** giây, rồi **Save Changes**. Sau khi lưu, mở lại trang để kiểm tra các giá trị. [Rotation](https://auth0.com/docs/secure/tokens/refresh-tokens/configure-refresh-token-rotation) · [Maximum và idle lifetime](https://auth0.com/docs/secure/tokens/refresh-tokens/configure-refresh-token-expiration)

### Áp dụng qua Wizard mới

1. Xác định đúng tenant, API và ứng dụng ChatGPT theo Client ID và callback hiện có. Lấy một access token **Auth0 Management API** ngắn hạn của chính tenant, chỉ có `read:resource_servers`, `update:resource_servers`, `read:clients` và `update:clients`. Với cơ chế M2M của Auth0, quản trị viên cấp bốn quyền cho một ứng dụng quản trị trong **Applications → APIs → Auth0 Management API → Machine to Machine Applications** và lấy token theo tài liệu Auth0. Dùng cách thủ công ở trên nếu chưa có token giới hạn quyền. [Management API access tokens](https://auth0.com/docs/secure/tokens/access-tokens/management-api-access-tokens)
2. Ở bước **OAuth client**, điền Client ID và callback, dán token vào ô **Management API token**, bấm **Áp dụng 60 ngày…**. Đọc tenant, API và Client ID trong hộp xác nhận trước khi tiếp tục. Hạn access token áp dụng cho toàn bộ API AgentBridge đã chọn. Wizard chỉ dùng token cho lần thao tác này và xóa khỏi ô nhập; token không được lưu trong cấu hình hay log.
3. Nếu cập nhật dừng giữa chừng, xem phần API và phần ứng dụng trong Dashboard, rồi chạy lại cùng cấu hình với token ngắn hạn còn hiệu lực. Wizard kiểm tra lại thiết lập hiện có trước khi ghi. [API cập nhật resource server](https://auth0.com/docs/api/management/v2/resource-servers/patch-resource-servers-by-id) · [API cập nhật client](https://auth0.com/docs/api/management/v2/clients/patch-clients-by-id)

### Tenant cũ và cách xác minh refresh

- Áp dụng preset cho đúng API và OAuth client đã kết nối. Giữ nguyên issuer, API Identifier và tài khoản Auth0 để tiếp tục dùng pairing cũ. Access token đã cấp giữ `exp` cũ; thời hạn tuyệt đối của refresh token hữu hạn thường được xác định lúc cấp. Thời hạn idle có thể cập nhật sau lần đổi token thành công. Nếu cần nhận bộ token theo preset, vào trang quản lý kết nối ChatGPT, chọn kết nối lại/authorize lại một lần bằng cùng người dùng Auth0. [Auth0 về thời hạn token đã cấp](https://auth0.com/docs/secure/tokens/refresh-tokens/configure-refresh-token-expiration)
- Trên tenant và workspace thử của bạn, có thể mở **Network** trong công cụ phát triển của trình duyệt trước khi kết nối lại, bật **Preserve log**, rồi chỉ kiểm tra tham số `scope` ở yêu cầu **/authorize** tới Auth0. Cần thấy mục `offline_access` riêng trong danh sách scope và `code_challenge_method=S256`. Nếu ChatGPT cung cấp trường scope chính thức cho kết nối đó, dùng trường ấy và kiểm tra lại yêu cầu thực tế. Việc Auth0 bật **Allow Offline Access** không tự thêm scope vào yêu cầu. Giữ lại kết quả kiểm tra dạng có/không; tránh lưu HAR, code, state và token.
- Để chứng minh ChatGPT thực sự refresh, trên tenant thử đặt access token ngắn, kết nối lại, đợi hết hạn rồi gọi `device_list` mà không đăng nhập lại. Nếu có quyền xem log, vào **Monitoring → Logs**, lọc `type:sertft` và đối chiếu Client ID cùng thời điểm yêu cầu. Trình duyệt chỉ thấy bước authorize; bước đổi token có thể chạy phía máy chủ ChatGPT. Nếu không thấy `offline_access` hoặc chưa có bằng chứng đổi token, xem 60 ngày là cấu hình Auth0 chưa được xác nhận cho kết nối đó. [Mã sự kiện Auth0](https://auth0.com/docs/deploy-monitor/logs/log-event-type-codes)

## Checklist và lỗi thường gặp

| Dấu hiệu | Kiểm tra trong Wizard hoặc Dashboard |
| --- | --- |
| Wizard chưa báo kết nối HTTPS/OAuth hợp lệ | Bấm **Kiểm tra kết nối**. Metadata tại `/.well-known/oauth-protected-resource/mcp` phải có resource đúng URL `/mcp`, `authorization_servers` đúng issuer và bốn scope. Yêu cầu MCP chưa đăng nhập phải trả **401** kèm `WWW-Authenticate: Bearer` chứa `resource_metadata` đúng URL trên. |
| Báo sai audience hoặc userinfo | Đối chiếu **Identifier** từng ký tự với URL Wizard sao chép; bật **Resource Parameter Compatibility Profile** đúng tenant. |
| Callback mismatch hoặc lỗi PKCE | Sao chép lại callback từ đúng kết nối ChatGPT; kiểm tra **Allowed Callback URLs**, **Authorization Code**, public client **None** và issuer discovery hỗ trợ `S256`. |
| Denied, thiếu scope hoặc không thấy tool | Kiểm tra **Application Access → User-Delegated Access**, bốn quyền của client, quyền người dùng khi dùng RBAC, rồi authorize lại. Kiểm tra máy đã ghép, Full Access và trạng thái provider trong Wizard. |
| Không đăng nhập được hoặc báo connection disabled | Kiểm tra đang dùng đúng tenant và người dùng đúng connection; bật ứng dụng trong tab **Applications** của connection. |
| Hết phiên sớm | Kiểm tra `offline_access`, **Refresh Token** grant, hai lifetime và lần đổi token thực tế. Nếu vừa đổi preset hoặc nhận `invalid_grant`, thử kết nối lại bằng tài khoản Auth0 đã ghép. |

