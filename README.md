# TLaunchCraft — Windows Offline / LAN Minecraft Launcher & Dedicated Server

**TLaunchCraft** là bộ launcher Minecraft Java (Windows 64-bit) tập trung vào **hồ sơ Offline (non-pre)**, **chơi Singleplayer**, **import modpack CurseForge/Forge cô lập** và **tự host Dedicated Server qua mạng LAN / Radmin VPN**, không yêu cầu đăng nhập Microsoft/Xbox/Premium.

> **Lưu ý pháp lý & minh bạch kiểm chứng:**
> - Hồ sơ Offline không thay thế bản quyền Minecraft. Repository này **không** chứa hay phân phối lại file `.exe`/`.jar` bên thứ ba, asset Minecraft, token hay dữ liệu có bản quyền nào.
> - Không bao giờ mở port public Internet cho máy chủ bật `online-mode=false` (chỉ dùng trong mạng LAN nội bộ hoặc VPN tin cậy như Radmin VPN).
> - Các tính năng bên dưới đã được triển khai, khóa kiểm tra bằng unit/integration test và CI Windows (kể cả build gói cài đặt NSIS); trải nghiệm gameplay thực tế trên từng modpack nặng vẫn cần người dùng xác minh trực tiếp trên máy thật.

---

## 1. Đã làm được những gì?

### A. Hồ sơ Offline & lưu trữ SQLite cô lập (`tl-core`, `tl-storage`)
- Quản lý **Offline Profile** với UUID bền vững lưu trong SQLite (`launcher.sqlite3`) và chuẩn **Vanilla Offline UUID v3** (`OfflinePlayer:<username>`) thống nhất giữa Client và Dedicated Server.
- Cô lập dữ liệu từng instance trong thư mục riêng; khi xóa instance từ giao diện, dữ liệu và `saves/` được chuyển an toàn sang `deleted-instances/<uuid>` (không xóa mất world, không chạm vào thư mục CurseForge gốc).
- Bảo vệ cập nhật đồng thời bằng kiểm tra revision (CAS) cho profile, instance và cấu hình Java/RAM.

### B. Tải game Vanilla & cài Modpack Forge chính thức (`tl-game`, `tl-loader`, `tl-pack`)
- **Tải Mojang đa luồng & chống hỏng cache:**
  - Dùng chung HTTP client pooling (`reqwest` + `rustls`), tải song song tối đa 24 worker với `connect_timeout`, `timeout`, retry tự động khi đứt body/5xx/429, hỗ trợ hủy (`cancel`) giữa chừng.
  - Kiểm tra SHA-1 & kích thước mọi artifact; tự thay thế atomic file hỏng chỉ trong phạm vi `cache/mojang/**` (chặn symlink/reparse point và path traversal `..`), không ghi đè file người dùng bên ngoài cache.
- **Hỗ trợ các bản Forge đã kiểm định (checksum-pinned):**
  - **Minecraft 1.16.5:** Forge `36.2.29`, `36.2.34`, `36.2.42` (**Java 8**).
  - **Minecraft 1.20.1:** Forge `47.4.0`, `47.4.10` (**Java 17** — tương thích các modpack như *DeceasedCraft Beta 5.11.23*).
  - Tự động ưu tiên IPv4 sticky khi `maven.minecraftforge.net` trả 404/timeout, tải thư viện Forge song song (8 worker) và cache output của Forge processor.
- **Import Modpack CurseForge theo 2 cách:**
  1. **Chỉ cần thư mục CurseForge đã cài (không cần ZIP gốc, không cần CurseForge API key):** đọc `minecraftinstance.json`, tái sử dụng cache `Install/assets/objects` cục bộ (hard-link cùng ổ đĩa, tự fallback stream-copy khác ổ/FAT32/exFAT), hash & copy song song các mod JAR cùng config (`config/`, `defaultconfigs/`, `kubejs/`, `scripts/`, `resourcepacks/`, `shaderpacks/`, `thingpacks/`, `global_packs/`...), tuyệt đối không đọc hay sửa `saves/`.
  2. **Import từ file CurseForge `.zip`** (tùy chọn khi có `CURSEFORGE_API_KEY`): kiểm tra manifest, resolve file qua API chính thức, hỗ trợ nhập thủ công từng mod bị hạn chế tải (manual import có đối chiếu SHA-1).
- **Add-on tùy chọn (opt-in, tải từ Modrinth và xác minh hash):**
  - **LAN Properties** (Forge `1.20.1` — `47.4.0` & `47.4.10`).
  - **Custom Skin (`CustomSkinLoader`)** (Forge `1.16.5` & `1.20.1`).

### C. Dedicated Server tự host cho LAN / Radmin VPN (`tl-lan`, `server_ops.rs`)
- **Import Server Pack ZIP an toàn:** tự xử lý ZIP lồng thư mục wrapper, chặn zip-slip, zip-bomb và symlink; rollback sạch nếu lỗi.
- **Tự nhận diện & cài Forge Server (`forge-*-installer.jar`):** chạy bằng Java 17 ẩn cửa sổ (`CREATE_NO_WINDOW`), có timeout và dọn sạch cây tiến trình con khi treo/hủy; kiểm tra file `win_args.txt` sau cài đặt.
- **Tách riêng thư mục World:** truyền `--universe <instance-root>` để world luôn nằm tại `<instance-root>/world`, không bị ghi đè khi cập nhật `server-pack/`.
- **Đồng bộ `server.properties` an toàn:** luôn giữ `level-name=world`, hỗ trợ `online-mode=false` cho non-pre, phân tách rõ **Local only (`127.0.0.1`)** và **Trusted LAN / Radmin VPN (`0.0.0.0` hoặc IPv4 RFC1918 cụ thể)** mà không làm hỏng các khóa tùy biến khác của modpack; tự tạo file `.bak` trước khi ghi atomic.
- **Tự động hiện IPv4 kết nối + nút Copy:** gọi trực tiếp Win32 `iphlpapi::GetIpAddrTable` (không mở cửa sổ cmd), tự phân loại và xếp ưu tiên **Radmin VPN (`26.x.x.x`)**, **LAN (`192.168.x.x` / `10.x.x.x` / `172.16-31.x.x`)**, **VPN (`100.64.x.x`)** kèm port để copy gửi bạn bè.
- **Live Console & Vòng đời ổn định:**
  - Chặn gửi lệnh `stop` / `/stop` / `minecraft:stop` trong khung lệnh console (bắt buộc dùng nút **Graceful Stop**).
  - Nhận log theo con trỏ tăng dần (`after_sequence`), giữ tối đa 400 dòng cuối, không mất đuôi log khi server xả log dày, tự đồng bộ lại khi sequence reset, dừng tự cuộn khi người dùng kéo lên đọc.
  - Phát hiện riêng **Crash** và **Java OutOfMemoryError (OOM)**.
- **Backup & Restore World có xác minh hash:** chỉ cho phép khi server ở trạng thái `Stopped`; khi Restore luôn giữ lại world cũ tại `world.pre-restore-*`, không bao giờ xóa dữ liệu cũ.

### D. Skin Studio & Trusted LAN Skin Sync (`tl-skin`, `skin_ops.rs`)
- Nhập skin PNG `64×64` / `64×32` (Classic / Slim), xem trước texture, gắn theo từng profile hoặc ghi đè riêng từng instance.
- Hỗ trợ đồng bộ skin opt-in trong mạng LAN tin cậy (Host / Guest) qua session token che mặc định, tự dọn cấu hình LAN của `CustomSkinLoader` khi dừng phiên.

### E. Ứng dụng Desktop Windows & đóng gói cài đặt (`apps/desktop`)
- Xây dựng bằng **Tauri v2 + React 18 + TypeScript + Vite + WebView2**.
- Không nháy cửa sổ terminal trên Windows (`CREATE_NO_WINDOW` cho toàn bộ lệnh `Command::new` / Java / PowerShell).
- Đẩy tác vụ I/O, SQLite, hash, giải nén, start/stop/command server sang `spawn_blocking`; polling `setTimeout` nối đuôi tự tạm dừng khi ẩn cửa sổ (`document.hidden`); tối ưu CSS nhẹ cho WebView2.
- Đóng gói sẵn bộ cài **Windows NSIS (`.exe`)** có workflow kiểm thử cài đặt độc lập (`G8`).

---

## 2. Dự án được xây dựng dựa vào nền tảng & tài liệu nào?

### Công nghệ & thư viện cốt lõi
| Thành phần | Công nghệ / Nguồn sử dụng |
| --- | --- |
| Core Engine | **Rust** (workspace `edition = 2021`, `rust-version = 1.88` cho crates lõi; `stable >= 1.90` cho Tauri desktop) |
| Desktop Shell & UI | **Tauri v2** (`tauri 2.11`, `tauri-plugin-dialog`), **React 18**, **TypeScript 5.6**, **Vite 5**, **WebView2** (Windows) |
| Lưu trữ cục bộ | **SQLite** (`rusqlite 0.34` bundled + backup API) |
| Mạng & bảo mật | `reqwest 0.12` (`rustls` + `webpki-roots`), `sha1`, `sha2`, `md5`, `zip 2.6`, `uuid`, `chrono` |
| Win32 Native API | `GlobalMemoryStatusEx` (đọc RAM thật không gọi PowerShell/WMI), `GetIpAddrTable` (`iphlpapi.dll` — liệt kê IPv4 LAN/Radmin), `MoveFileExW` (thay thế file atomic), Windows Job Objects & `CREATE_NO_WINDOW` (`0x0800_0000`) |
| Kiểm thử | `cargo test` (Rust unit/integration tests), `Vitest` (Frontend state & IPC contract tests), GitHub Actions (`windows-latest`) |

### Cấu trúc Workspace
| Đường dẫn | Vai trò |
| --- | --- |
| `crates/tl-core` | Kiểu dữ liệu dùng chung (`OfflineProfile`, `GameInstance`, `LaunchRequest`) & chuẩn Offline UUID v3 |
| `crates/tl-storage` | Lưu trữ SQLite, migration, CAS revision, cô lập thư mục dữ liệu & anchor biên lai Forge |
| `crates/tl-game` | Kế thừa version JSON, luật OS/arch, tải Mojang đa luồng 24 worker, giải nén natives & xác minh SHA-1 |
| `crates/tl-loader` | Bảng phát hành Forge chính thức (checksum-pinned), kiểm toán `install_profile.json` & thực thi processor trong Windows Job Object |
| `crates/tl-pack` | Inspect/stage modpack CurseForge/Modrinth/Prism, import thư mục CurseForge không cần API, lắp ráp/publish instance Forge, opt-in LAN Properties & CustomSkinLoader |
| `crates/tl-lan` | Dedicated Server (import ZIP, Forge installer runner, `--universe`, `server.properties`, process supervisor, backup/restore, offline players) & dịch vụ LAN Skin |
| `crates/tl-skin` | Thư viện skin cục bộ, kiểm tra PNG, cấu hình `CustomSkinLoader` |
| `apps/desktop` | Giao diện React/TS (`src/`) và cầu nối Tauri IPC (`src-tauri/`) |

### Cơ sở nghiên cứu, đặc tả & nguồn dữ liệu chính thức
- **Cơ sở nghiên cứu ban đầu:** phân tích tĩnh hành vi launcher offline/LAN từ [PROVENANCE.md](PROVENANCE.md) (nghiên cứu cấu trúc TLauncher 2026 starter/installer & bytecode 2.923 để thiết kế kiến trúc sạch từ đầu bằng Rust — không tái sử dụng hay đính kèm mã nguồn/binary gốc).
- **Đặc tả kỹ thuật & lộ trình:**
  - [ROADMAP.md](ROADMAP.md)
  - [Modpack Archive Import Contract v1](docs/specs/MODPACK_ARCHIVE_IMPORT_v1.md)
  - [Offline Skin Manager Contract v1](docs/specs/OFFLINE_SKIN_MANAGER_v1.md)
  - [Live Control Reports](docs/control/LIVE_REPORTS.md)
- **Nguồn tải dữ liệu chính thức tại runtime (khi người dùng chạy app):**
  - Mojang: `piston-meta.mojang.com`, `piston-data.mojang.com`, `libraries.minecraft.net`, `resources.download.minecraft.net`
  - Forge Maven: `maven.minecraftforge.net`, `repo.maven.apache.org`
  - Modrinth (chỉ khi bật add-on tùy chọn): `api.modrinth.com`, `cdn.modrinth.com`
  - CurseForge API (chỉ khi chọn quy trình ZIP và tự cấu hình `CURSEFORGE_API_KEY`).

---

## 3. Hướng dẫn sử dụng (Windows)

### Yêu cầu hệ thống
- **Hệ điều hành:** Windows 10 / 11 (64-bit), có **Microsoft Edge WebView2 Runtime** (mặc định có sẵn trên Windows 10/11).
- **Java Runtime:**
  - **Java 8 (64-bit)** cho Minecraft `1.16.5`.
  - **Java 17 (64-bit)** (khuyến nghị Eclipse Temurin / Adoptium 17) cho Minecraft `1.20.1` và Dedicated Server.
- **RAM khuyến nghị:** 16–32 GB nếu vừa tự host Dedicated Server vừa chơi các modpack nặng (ví dụ *DeceasedCraft Beta 5.11.23*).

### Cài đặt ứng dụng
- **Cách 1 (Khuyến nghị):** Chạy file cài đặt **Windows NSIS (`tlauchcraft_*_x64-setup.exe`)** tải từ artifact workflow `G8 Windows NSIS installer validation` trên GitHub Actions hoặc bản build phát hành.
- **Cách 2 (Build từ source):**
  ```powershell
  # Kiểm tra workspace Rust lõi (Rust 1.88+)
  cargo test --locked --workspace --all-targets

  # Build frontend & gói cài đặt Windows NSIS (cần Node.js 22+ và Rust stable >= 1.90)
  cd apps/desktop
  npm ci
  npm test
  npm run tauri build -- --bundles nsis
  ```
  File cài đặt đầu ra nằm tại `apps/desktop/src-tauri/target/release/bundle/nsis/`.

---

### Quy trình 1: Tạo tài khoản Offline & chơi Modpack CurseForge (Client)
1. Mở **TLaunchCraft** → vào tab **Offline profiles** → nhập tên nhân vật (3–16 ký tự `A-Z`, `0-9`, `_`) → bấm **Create profile**.
2. Vào tab **Modpack library** → mục **Import Installed CurseForge — Chỉ cần thư mục**:
   - Bấm **Chọn thư mục modpack đã cài** và trỏ tới thư mục profile CurseForge có sẵn `minecraftinstance.json` và `mods/` (ví dụ `...\CurseForge\Minecraft\Instances\DeceasedCraft`).
   - Chọn **Tài khoản Offline** vừa tạo.
   - Chọn **Tự động chọn Java theo modpack** (hoặc chọn thủ công file `java.exe` bản 8/17).
   - Tick đồng ý chạy Java Forge trên máy Windows.
   - *(Tùy chọn)* Tick **LAN Properties** (nếu muốn mở LAN từ Singleplayer trên Forge `1.20.1/47.4.0` hoặc `47.4.10`) và/hoặc **Custom Skin**.
   - Bấm **Import Folder → Install Forge → Play**. Launcher sẽ tái sử dụng cache asset cục bộ, copy/hash mod vào instance riêng và cài Forge chính thức.
3. Vào tab **Settings** → chọn instance vừa tạo để điều chỉnh **Initial RAM (Xms)** và **Maximum RAM (Xmx)** (mặc định 8192 MB cho máy đủ RAM; với modpack nặng có thể giữ `8192–10240 MB`) → bấm **Save Java & Memory**.
4. Vào tab **Overview** → chọn Profile & Instance đã `ready` → bấm **Launch Minecraft**.

---

### Quy trình 2: Tự host Dedicated Server chơi chung non-pre qua LAN / Radmin VPN
1. Cài và bật **Radmin VPN** (tạo/vào chung phòng với bạn bè để có IP `26.x.x.x`), hoặc kết nối chung mạng LAN nội bộ.
2. Trong **TLaunchCraft**, mở tab **Dedicated Server**:
   - Mục **Import Server Pack ZIP**: bấm **Browse ZIP** chọn file server pack `.zip`, nhập **Server ID** (không dấu, ví dụ `deceasedcraft-01`) và **Display name** → bấm **Import server pack**.
   - Mục **Server instance**: chọn server vừa import, bấm **Kiểm tra Java 17** để xác nhận máy có Java 17.
3. Cấu hình mạng ở mục **Network & `server.properties`** (khi server đang `Stopped`):
   - Tick **Trusted LAN / Radmin VPN (opt-in)** → ô `Bind IPv4` tự chuyển sang `0.0.0.0` (lắng nghe cả mạng LAN lẫn Radmin VPN `26.x.x.x`; bạn cũng có thể chọn bind riêng 1 IP RFC1918 nếu muốn).
   - Đảm bảo ô **`online-mode`** đang **tắt** để tài khoản non-pre/offline kết nối được.
   - Giữ port mặc định `25565` (hoặc đổi port mong muốn), chỉnh `View distance` / `Simulation distance` nếu cần → bấm **Save config**.
4. Bấm **Start**:
   - Lần đầu khởi chạy, launcher tự chạy `forge-*-installer.jar` (nếu server pack dùng installer) rồi khởi động Minecraft Server.
   - Nếu **Windows Defender Firewall** hiện thông báo cho `java.exe`, bấm **Allow access** để cho phép bạn bè kết nối qua LAN/Radmin VPN.
   - Theo dõi tiến trình boot tại **Live Console** cho đến khi server báo `Running` / `startup-ready`.
5. Chia sẻ địa chỉ cho bạn bè:
   - Ngay trong mục **Địa chỉ cho bạn bè kết nối**, bấm **Copy** dòng **Radmin VPN (`26.x.x.x:25565`)** hoặc **LAN (`192.168.x.x:25565`)**.
   - Bạn bè mở game (cùng modpack/version, profile offline khác tên) → **Multiplayer → Direct Connect** → dán địa chỉ vừa copy để vào chơi.
   - Nếu máy chủ cũng chơi trên chính máy đó, dùng `127.0.0.1:25565`.

#### Mẹo vận hành Dedicated Server an toàn
- **Tăng RAM cho server modpack nặng (như DeceasedCraft):** Mở file `user_jvm_args.txt` trong thư mục `server-pack/` của server instance (nằm trong `%APPDATA%\tlauchcraft\dedicated-servers\<server-id>\server-pack\`) và chỉnh `-Xmx8G` hoặc `-Xmx10G` trước khi Start.
- **Tắt server đúng cách:** Luôn bấm nút **Graceful Stop** (không gõ `stop` vào ô lệnh console — launcher cố tình chặn để đảm bảo lưu world và quản lý trạng thái chuẩn).
- **Sao lưu & khôi phục World:** Dừng server về `Stopped` → vào mục **Backups** → nhập tên backup → **Create backup**. Khi bấm **Restore**, world hiện tại luôn được giữ nguyên sang `world.pre-restore-*` để phòng rủi ro.

---

### Quy trình 3: Skin Studio & Trusted LAN / Radmin VPN Skin Sync (tùy chọn)
1. Vào tab **Skin studio** → chọn Profile, đặt tên skin, chọn model **Classic** hoặc **Slim** → bấm **Import PNG** (hỗ trợ PNG `64×64` / `64×32`) → bấm **Use for profile** (hoặc **Override instance**).
2. Muốn thấy skin nhau qua **LAN** hoặc **Radmin VPN (`26.x.x.x`)** (yêu cầu instance của cả Host và bạn bè đều tích `Custom Skin` lúc import):
   - **Host:** chọn tab **Host**, chọn IPv4 **Radmin VPN (`26.x.x.x`)** hoặc **LAN (`192.168.x.x`)** (bấm **Refresh IP** nếu vừa mới bật Radmin VPN), bấm **Start Host**, rồi gửi **LAN Skin URL** (Copy URL) và **Session Token** (Copy Token) cho bạn bè.
   - **Guest:** chọn tab **Guest**, dán **LAN Skin URL**, **Session Token**, chọn instance Forge → bấm **Join & Sync Skin** rồi mới bấm **Launch Minecraft** (Host cũng bấm Launch sau khi Start Host để CustomSkinLoader dùng nguồn LAN).
   - Khi chơi xong, Host bấm **Stop Host** để tắt dịch vụ và tự dọn cấu hình LAN trong `CustomSkinLoader.json`.
