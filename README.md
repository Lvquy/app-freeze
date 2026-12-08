# AppFreeze

AppFreeze nén và khôi phục ứng dụng macOS, thư mục game và thư mục dữ liệu. Bản desktop dùng Rust và egui. Toàn bộ quá trình chạy trên máy.

## Dùng giao diện

Mở `dist/AppFreeze.app` trong Finder, hoặc chạy `cargo run --release --locked` từ thư mục dự án.

1. Tìm theo tên hoặc đường dẫn bằng ô tìm kiếm (`⌘F`). Danh sách hiển thị biểu tượng macOS và dung lượng đang chiếm trên ổ, từ lớn đến nhỏ. Tab **Bản lưu** xếp theo kích thước bản nén. Dùng **+ Thêm mục** hoặc kéo thả để chọn gói `.app` hoặc thư mục ở vị trí khác.
2. Bấm **Phân tích** để ước tính dung lượng sau nén từ mẫu dữ liệu. Mức **Cân bằng** (Zstandard 6) là mặc định.
3. Thoát ứng dụng cùng tiến trình cập nhật, rồi bấm **Đóng băng** và xác nhận. AppFreeze tạo bản lưu `.tar.zst`, đọc lại luồng giải nén để kiểm tra BLAKE3, kiểm tra thư mục nguồn rồi dọn bản gốc.
4. Trong lúc nén hoặc xác minh, dùng **Tạm dừng**, **Tiếp tục** hay **Hủy nén** cạnh thanh tiến độ. Hủy sẽ dọn bản nén tạm và giữ thư mục gốc. Các nút tắt khi AppFreeze bắt đầu lưu chính thức và dọn bản gốc.
5. Trong tab **Bản lưu**, bấm **Kiểm tra**, **Khôi phục**, hoặc **Khôi phục & mở** với gói `.app`. AppFreeze giải nén vào thư mục tạm trên ổ đích, kiểm tra chữ ký nếu chữ ký ban đầu hợp lệ, rồi chuyển thư mục về vị trí cũ. Khi khôi phục thành công, AppFreeze dọn bản nén để tránh chiếm dung lượng hai lần.

Kho mặc định nằm ở `~/Library/Application Support/AppFreeze/Vault`. AppFreeze lưu đường dẫn gốc và checksum trong `manifest.json` cạnh file nén, cùng bản sao biểu tượng nếu đọc được từ macOS. Giữ nguyên thư mục của từng bản lưu khi sao lưu hoặc chuyển kho.

## Dùng CLI

```sh
cd /Users/lvquy/dev/app-freeze
cargo build --release --locked

target/release/app-freeze scan
target/release/app-freeze analyze "/Applications/Ứng dụng.app"
target/release/app-freeze freeze "/Applications/Ứng dụng.app" --yes
target/release/app-freeze list
target/release/app-freeze verify MA_BAN_LUU
target/release/app-freeze restore MA_BAN_LUU --launch
```

Thay `MA_BAN_LUU` bằng mã `app-…` từ lệnh `list`. Bỏ `--launch` khi khôi phục thư mục. Để mở giao diện với kho trên ổ ngoài, dùng `target/release/app-freeze --vault "/Volumes/SSD/AppFreeze" gui`. Dùng lại cùng đường dẫn kho ở lần mở sau để xem các bản lưu đó.

## Dung lượng, metadata và tác vụ bị gián đoạn

- Ổ chứa kho cần đủ chỗ để tạo bản nén khi bản gốc vẫn còn. Ổ đích cần đủ chỗ cho bản giải nén. Dung lượng tiết kiệm là ước tính từ số block nguồn và kích thước bản nén. Snapshot APFS, dữ liệu chia sẻ block và cách hệ thống thu hồi block có thể ảnh hưởng dung lượng trống thực tế.
- **Toàn bộ trên ổ** dùng MB/GB thập phân và đo toàn bộ mục đã chọn, kể cả các phiên bản cũ bên trong gói. Dung lượng hiển thị trong Finder có thể chênh lệch khi dùng số đã lưu trước đó hoặc khi so với kích thước dữ liệu tính theo byte.
- AppFreeze chỉ đóng gói mục đã chọn. Nếu ứng dụng có thư viện game, cấu hình hay dữ liệu trên đường dẫn khác, chúng vẫn ở vị trí riêng. Symlink trong thư mục được lưu dưới dạng symlink.
- Để đóng gói và khôi phục, AppFreeze dùng tar của macOS với metadata Apple. Thao tác dùng quyền tài khoản hiện tại. Các thư mục con trên ổ gắn riêng và tệp đặc biệt như socket khiến thao tác dừng trước khi dọn bản gốc.
- Khi thấy trạng thái **Còn bản gốc tạm**, dùng **Dọn bản gốc tạm** hoặc `finish-freeze MA_BAN_LUU`. AppFreeze xác minh lại bản lưu trước khi dọn. Nếu đường dẫn gốc đang có dữ liệu, AppFreeze giữ bản lưu và từ chối ghi đè.
- Bản 0.1 triển khai đóng băng bằng Zstandard. Nén trực tiếp ở cấp APFS và deduplication thuộc lộ trình sau.

## Đóng gói và kiểm thử

```sh
scripts/package-macos.sh
cargo test --locked --release
cargo clippy --locked --all-targets -- -D warnings
```

AppFreeze dùng `icon.png` ở thư mục dự án cho Dock khi chạy. Script dùng cùng ảnh để đóng gói biểu tượng cho `dist/AppFreeze.app` và ký ad hoc để chạy cục bộ.
