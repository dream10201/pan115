# Pan115

115 网盘桌面客户端，基于 Rust、[GPUI](https://www.gpui.rs) 与 [GPUI Kit](https://gpui-kit.com) 构建，支持 Windows、macOS 与 Linux。

## 功能

- 手机扫码授权登录（OAuth 2.0 + PKCE），令牌自动续期
- 文件浏览、搜索、排序、新建文件夹、重命名、星标、移动、复制、删除，右键菜单与快捷键
- 上传（秒传、二次校验、分片上传、拖拽上传）与下载（文件夹递归下载、断点续传）
- 云下载任务管理与配额查看
- 回收站还原、彻底删除与清空
- 浅色 / 深色外观

## 使用

需要先在 [115 开放平台](https://open.115.com/) 创建应用并获得 AppID，首次启动时在登录页填写。

构建时设置环境变量 `PAN115_APP_ID` 可预置 AppID；在 GitHub Actions 中对应仓库 Secret `PAN115_APP_ID`。

```sh
cargo run --release
```

Linux 构建需要 `libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev`，运行需要可用的 Vulkan 驱动。

推送 `v*` 标签会自动构建各平台可执行文件并发布到 Releases。

## 快捷键

`Ctrl` 在 macOS 上为 `⌘`。

| 按键 | 操作 |
| --- | --- |
| `F5` / `Ctrl+R` | 刷新 |
| `Ctrl+O` | 上传 |
| `Ctrl+Shift+N` | 新建文件夹 |
| `F2` | 重命名 |
| `Delete` | 删除 |
| `Backspace` / `Alt+↑` | 返回上一级 |
| `Ctrl+A` | 全选 |
| `Ctrl+F` | 搜索 |
| `Esc` | 取消选择 |

双击文件夹进入，双击文件下载。
