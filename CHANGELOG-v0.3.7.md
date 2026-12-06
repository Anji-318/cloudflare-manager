# Cloudflare 多账户管理系统 v0.3.7 更新日志

- **发布类型**：功能新增 + 体验优化
- **发布日期**：2026-12-06
- **对比基线**：v0.3.6（2026-11-01）

---

## 一、新增：半自动注册向导（核心功能）

仪表盘与账户管理页的「添加账户」旁新增「注册账号」入口，打开注册向导，逐个完成新账号的注册与入库。

**设计边界**：工具只负责**备料、打开官网、入库**三件事；注册页面的填写、Turnstile 人机验证、邮箱验证与提交全部由用户在系统浏览器中手动完成。工具不接管浏览器、不代填页面、不代点提交、不提取邮箱验证链接、不破解人机验证。

### 流程

1. **备料**：填写注册邮箱，密码可手动输入或一键生成 20 位（ring 安全随机 + 拒绝采样，大小写字母 + 数字 + 特殊字符，保证至少含一位数字与一位特殊字符，满足 Cloudflare 密码要求），加入待注册队列。支持批量导入（每行一个邮箱，也可逗号/分号分隔）：自动生成强密码并跳过已在账户库、已在队列或格式非法的邮箱。队列可先攒多个账号逐个处理，进度保存在本地，中途关闭向导不丢失。
2. **注册**：在队列项上点「打开官网注册（手动填写）」，用系统浏览器打开官网注册页；「复制邮箱」「复制密码」一键取用（剪贴板 15 秒后自动清理），手动填写并完成真人验证与提交；邮箱验证请在自己的邮箱系统中查收邮件并点击验证链接。
3. **入库**：注册完成后点「打开 API 令牌页」查看 Global API Key，粘贴回队列项，点「验证并入库」即完成校验与保存（复用既有 `validate_credential`，有效性由 Cloudflare 接口实测），并自动提示下一个待注册账号。

队列项带状态徽标：待注册 / 注册中 · 待完成验证 / 待粘贴 Key / 已入库。向导顶部有流程状态栏，实时提示当前步骤。

### 后端改动（src-tauri/src/lib.rs）

- 新增 `SignupDraft` 结构，草稿存于 Tauri Store（`accounts.json` 的 `signup_drafts` 键），与账户数据同文件、互不影响；草稿 id 为 `draft_<毫秒>_<3字节随机hex>`，防同毫秒冲突。
- 新增命令：`generate_signup_password`、`list_signup_drafts`、`save_signup_draft`、`get_signup_draft_password`、`set_signup_draft_status`、`delete_signup_draft`、`batch_save_signup_drafts`。
- `save_signup_draft` / 批量导入内置邮箱格式校验与账户库去重；`batch_save_signup_drafts` 返回 `{added, skipped}` 统计。
- 队列中的密码复用现有 `encrypt_token`（AES-256-GCM）加密存储，明文仅在点「复制密码」时临时解密，不落明文。
- 入库复用既有 `validate_credential` + `save_account`，既有命令零删除。

> 说明：开发过程中曾试验自动填表 / 内嵌 WebView2 窗口 / CDP 控制浏览器等方案，最终按上述合规边界回退为手动注册。后端仍保留 `autofill_signup_fields`、`launch_browser_assistant`、`browser_get_targets` 及注册窗口相关命令，前端已不再调用，后续版本清理。

### 前端改动（src/index.html、src/app.js）

- 新增注册向导弹窗（`modal-signup`）：流程状态栏 + 备料区 + 批量导入区 + 队列区，样式沿用现有弹窗与配色；`src/tailwind.css` 已重新构建。
- 仪表盘与账户管理页各新增一个「注册账号」按钮。
- `app.js` 新增注册向导逻辑一节（队列渲染、复制、状态流转、入库、批量导入、剪贴板自动清理）。

### 文档

- `README.md`：功能清单新增注册向导条目；使用方式新增第 3 步；构建产物文件名与项目结构中的更新日志列表同步到 v0.3.7。
- `src/usage.html`：新增「注册新账号（半自动注册向导）」章节。

## 二、账户密码与密钥管理增强

- `Account` 新增 `password_encrypted` 字段（serde default，兼容旧数据）；`Credential` 新增 `password`；注册入库时草稿密码一并保存；`save_account` 仅在密码非空时才覆盖原值。
- 新增命令 `get_account_secrets`：返回解密后的 Token + 登录密码。
- 编辑弹窗：打开时读取明文填入输入框（type=text，可直接编辑），关闭时清空并恢复 password 类型；保存时新值为空则沿用编辑前的密钥/密码。
- 行内编辑同样预填明文并新增密码输入框；非编辑态列表只显示密钥类型标签，不显示明文。

## 三、Global API Key 新格式适配

- Cloudflare 新版 Global API Key 为 `cf_` 开头的字母数字串，旧版为纯十六进制；此前注册入库的前置格式校验（32~40 位十六进制）会误伤新格式密钥。
- **彻底移除**注册入库的前置格式校验：仅保留非空检查，并自动去除粘贴时带入的空白与换行；密钥有效性完全由 Cloudflare 接口实测，与「添加账户」行为一致，Cloudflare 以后再改格式也不会被前端误拦。
- `isGlobalKeyShape`（粘贴密钥时自动切换认证方式）同步支持 `cf_` 新格式。
- 输入框提示、错误提示与使用说明中的「37 位十六进制」表述统一更新为「cf_ 开头的新格式」。

## 四、界面统一

- 仪表盘与账户管理页头部「注册账号」「+ 添加账户」按钮统一尺寸：`h-9 w-28`（112px 宽、36px 高），文字水平居中，两按钮仅配色不同。

## 五、构建脚本 build.bat 重写（77 行 → 500+ 行）

- **智能依赖探测**：Node.js、Rust（实跑 `cargo --version` + `rustc --version`，区分正常 / 缺默认工具链 / 工具链损坏三种状态并分别修复，不改动用户已选工具链）、MSVC BuildTools（vswhere 探测组件）、WebView2（HKLM/HKCU 三处注册表）、npm 依赖（`node_modules/.package-lock.json` 快照时间戳比对）。
- **按需安装**：先只读探测，仅缺失才安装；只有缺系统依赖时才 UAC 提权重启；GUI 安装器用 `start /wait` 阻塞等待完成；`RefreshPath` 从注册表重读 PATH。
- **国内网络适配**：rustup 官方源不可达时自动切 `rsproxy.cn`（尊重用户已配置的 `RUSTUP_DIST_SERVER`）；新增项目级 `src-tauri/.cargo/config.toml`（sparse 协议 + rsproxy-sparse 镜像）；NSIS 工具链从 gh-proxy / ghfast.top 镜像下载预置到 `%LOCALAPPDATA%\tauri\NSIS`（含 `nsis_tauri_utils.dll`，SHA1 校验），打包不再访问 github。
- **产物校验**：以 `src-tauri\target\release\cloudflare-manager.exe` 实际存在判定编译成功，杜绝 Rust panic 导致的误报成功。

## 六、权限与配置

- `src-tauri/capabilities/default.json`：新增 `shell:allow-execute`，scope 限定 `powershell`（供注册辅助试验命令使用，未暴露给外部加载的页面）。

## 七、兼容性

- 已存在的账户数据（`accounts.json`）无需任何处理；`signup_drafts`、`password_encrypted` 均为新增键，旧版本会忽略，不受影响。
- 除注册向导与上述增强外，不改动任何既有功能行为。

## 八、版本号

| 项 | v0.3.6 | v0.3.7 |
|---|---|---|
| package.json | 0.3.6 | 0.3.7 |
| Cargo.toml | 0.3.6 | 0.3.7 |
| Cargo.lock | 0.3.6 | 0.3.7 |
| tauri.conf.json | 0.3.6 | 0.3.7 |

## 九、构建

```bash
npm install
npm run tauri build
```

产物：

- 可执行文件：`src-tauri\target\release\cloudflare-manager.exe`
- 安装包：`src-tauri\target\release\bundle\nsis\cloudflare-manager_0.3.7_x64-setup.exe`
