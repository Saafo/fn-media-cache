<p align="center">
  <img src="assets/fn-media-cache-app-icon.png" width="128" alt="FN Media Cache 图标" />
</p>

# FN Media Cache

飞牛影视本地缓存服务。通过本地代理连接飞牛影视，提前缓存影片或后续剧集，继续使用原有播放器播放。

桌面 App 自带 Rust 后台，打开 App 就会启动已配置的服务。关掉窗口后，播放和下载会继续，随时可以从菜单栏打开窗口。按 ⌘Q 或在菜单栏选择退出，后台也会停止。下次打开 App 时，未完成的下载可以续传。

## 当前能力

- HTTP 代理与单文件 Range 缓存，支持断点续传、暂停和恢复；文件未下载完成时，也可读取已缓存部分，缺失部分回源。
- 取消任务、删除本地缓存、调整等待队列顺序；查看单片本地与回源读取量、下载速度和预计剩余时间。
- 搜索媒体库、浏览季集并选择下载；可配置后续剧集预取、限速与播放时让行。
- 同一服务器的多地址测速、下载优选与失败切换。
- 缓存容量管理、已看内容延时清理及手动保留。
- 自动重试、同账号会话恢复、轮换日志。
- 播放记录支持同步、本地和无痕三种模式。

目前构建与测试覆盖 macOS Apple Silicon。Windows 运行及桌面托管仍待验证；HLS、DASH、转码和跨域视频下载暂未支持。

## 运行后台

Rust 后台可独立运行，内嵌同一套管理页面。从源码构建时，先用 Node.js 22.12 或更新版本 构建页面。

```sh
npm --prefix desktop ci
npm --prefix desktop run build:web
cargo build --release --locked
./target/release/fn-media-cache init --upstream https://media.example.com
./target/release/fn-media-cache serve
```

把示例地址换成自己的飞牛影视服务器。`init` 生成本地 `fn-media-cache.toml`，不会覆盖已有文件；也可复制 `config.example.toml` 后修改。配置文件不要提交到仓库。

默认代理地址为 `http://127.0.0.1:28005`，管理地址为 `http://127.0.0.1:28006`。在管理页输入本机 `data/admin-token` 中的令牌，再让播放器连接代理地址并正常登录。

需要局域网播放器连接时，把配置中的 `proxy_listen` 改为 `0.0.0.0:28005`。管理接口仍仅允许本机访问。

## 检查运行状态

在配置所在目录运行：

```sh
./target/release/fn-media-cache doctor
```

也可以通过 `--config` 指定配置文件，通过 `--timeout-seconds` 调整单项检查的超时（默认 5 秒）。检查使用配置中的实际端口；通配监听地址会转为本机回环地址。

`doctor` 检查管理接口的健康响应，以及代理能否收到上游响应，不读取管理令牌、不创建数据目录，也不启动或停止后台。全部通过时退出码为 0，否则为非零。代理返回 2xx、3xx 或 4xx 表示可达，5xx 或网络失败表示异常；可达不代表登录或播放已经验证通过。

## 配置与使用

同一服务器的备用地址可以放进 `upstream_alternates`。地址必须属于同一台服务器，登录凭据会发送到这些地址。

取消任务会保留已下载的数据，并停止自动续跑；可以手动继续。删除缓存会停止任务并释放本地文件，正在使用的文件会等读写结束后清理。调整队列只影响等待中的任务，不打断当前下载。

播放读取统计按影片汇总本次后台运行期间的本地与回源字节，重启后清空；无痕模式不记录这项统计。缓存仍需向上游验证权限和文件版本，不提供离线鉴权。

播放飞牛原始媒体文件时，代理会把播放器读取的片段存入当前影片的下载任务。拖动进度条后，新位置的片段也会缓存。「优先下载正在播放的影片」默认开启，后台先补完当前影片，再继续其他任务。无痕播放不会自动创建下载任务。

后续剧集的自动预取默认关闭。预取集数、下载速率、缓存上限、看完后的保留时间、重试与日志参数都可配置。相关设置保存在本机，重启后保留。清理只删除本机缓存，不修改上游影片或观看记录。

缓存数据、登录会话和管理令牌只保存在本机。运行日志位于数据目录的 `logs/` 下，包含 `service.log` 和桌面操作的 `desktop.log`。分享日志前仍应检查内容。

在管理页的「下载与清理设置」里选择「播放记录」模式。

| 模式 | 最近播放与续播 |
|---|---|
| 同步记录 | 由飞牛服务器保存和读取 |
| 本地记录 | 由本地服务按账号保存，重启后仍可续播。首次开启时从空列表开始 |
| 无痕模式 | 拦截已适配的观看写入，保留原有云端列表的读取行为 |

本地记录适用于经过代理的客户端。切回同步时，代理不会上传本地记录。登录、查询片库和播放仍会访问飞牛服务器。开启本地记录后，预取可依据本地播放触发，自动清理依据管理页的「本地标记看完」。

## 构建桌面入口

先构建后台并放到桌面打包所需的位置：

```sh
mkdir -p bin
cp target/release/fn-media-cache bin/fn-media-cache-macos-arm64
cd desktop
npm ci
npm run tauri build -- --bundles app
```

从旧版升级后，App 首次启动服务时会停用旧的 macOS 登录启动项，继续使用原来的配置和缓存。

## 界面开发

准备好上面的后台可执行文件后，在 `desktop/` 运行 `npm run dev`。Vue 页面由 Vite 热更新。可用 `FN_MEDIA_CACHE_HOME` 指定单独的配置目录，代理和管理端口也要与日常服务错开。

## 开发验证

```sh
npm --prefix desktop ci
npm --prefix desktop run typecheck
npm --prefix desktop run build:web
cargo fmt --check
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

集成测试入口是 `tests/black_box.rs`，覆盖代理、原生缓存、多线路、预取清理、本地记录、无痕、会话恢复、部分缓存与任务管理、运行状态检查，以及 Unix 的 SIGTERM 正常退出。共用测试工具位于 `tests/support/`；测试会启动实际后台进程，通过 HTTP 验证行为，不需要 Python。

默认由 Cargo 构建待测程序。也可以针对已经构建好的 release 程序运行同一套集成测试：

```sh
cargo build --release --locked
FN_MEDIA_TEST_BINARY="$PWD/target/release/fn-media-cache" cargo test --locked --test black_box
```

这些测试使用临时目录、虚构凭据和本机模拟服务器，不需要真实影视账号。模拟测试不代表所有飞牛版本、播放器或真实网络环境均已通过验证。
