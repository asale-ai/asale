# Update controls and Cloak · v1.8.8

## Buying only

When every account has selling turned off, the daemon does not fetch, load or execute Cloak. This includes installations with an old cached module. A new buyer receives app update notifications by default. A check fetches version metadata. It does not download an installer. On a server, set both environment variables on the **daemon service** before its first start to disable background app updates and Cloak entirely.

```sh
ASALE_AUTO_UPDATE=off ASALE_CLOAK=off asale start
```

Restart an already running service with the desired environment. Check the effective state with `asale autoupdate status` and `asale cloak status`. Version compatibility checks for trading are separate from software updates.

## Selling and consent

The first sell switch opens a disclosure. On headless installs the same UI works in a browser, or use `asale cloak accept` to read and accept the notice on the terminal. Acceptance alone does not start selling. Existing sellers keep their enabled accounts on upgrade. A temporarily paused or offline account with its switch still on counts as selling.

Cloak is a separately signed, closed-source WebAssembly module. No Wasm payload is embedded in the app. While selling, the daemon checks its module CDN at startup and normally every six hours. The app update setting does not control this loop. Turning off the last sell switch cancels it, drops the active module and removes downloaded module files. The installation identity and rollback floor are kept. `ASALE_CLOAK=off` prevents loading, including cached copies. Claude subscription sales and module-based certification then cannot operate.

The [host](../cloak-host/src/lib.rs) provides no Wasm imports. The [calling code](../core/src/cloak.rs) determines which data crosses the boundary.

| Operation | Host inputs | Destination of the result |
| --- | --- | --- |
| Claude request preparation | Request body, session identifier, subscription flag, time, installation seed, nonce and version | The host uses the returned body and header instructions when sending the provider request. The body can contain user-supplied sensitive content. |
| Process certification | Challenge, process and session identifiers, timing and binary chunk digests | Asale certification API via the host |
| Subscription certification | Challenge, provider, model, session ID, account IDs, fingerprints, subscription tiers and selected profile fields including email if available | Asale certification API via the host |

The host supplies no OAuth or API-key credential field to these calls. Users should keep secrets out of prompts. A signature authenticates the publisher and file contents. It cannot independently establish what a closed-source module does internally.

## App updates

Use Settings or `asale autoupdate` with one of these options while the daemon is running.

| Command | Effect |
| --- | --- |
| `disable` | Turn off checks and installation. Removing an existing system task may require administrator permission. |
| `notify` | Check for releases without installing. |
| `enable` | Opt into automatic installation of signed app updates on an official build. |
| `default` | Notify buyers and automatically update official builds while selling. Source builds only check. |
| `status` | Report the effective mode and system job information. |

`asale update` requests a manual CLI and daemon update. An explicit preference overrides the account default. The old disabled preference is preserved. System-wide unattended updates require separate administrator registration with `asale autoupdate enable --system` or `--system-package` for a Debian package. A privileged task runs with its registered system permissions. Do not authorise one if updates should only run as your own user.

The [release verifier](../core/src/release.rs) checks the Ed25519 signature in `asale-update-v1.json` against a [pinned public key](../core/src/update-key.b64). The release binds the version, platform, name, size and SHA-256 of each installer. The client refuses unsigned updates and verifies the files before use. Cloak has its own key. The signed updater is available **after** installing v1.8.8 or later. Initial installation and earlier clients use their existing trust mechanisms.

## 中文说明

仅买入时默认仅检查新版本。所有账号关闭卖出后，客户端不会下载、加载或运行 Cloak。首次开启卖出前会说明组件用途，已开启卖出的老用户升级后保留设置。Cloak 独立签名、独立更新，参与 Claude 请求处理、进程和订阅认证。请求正文、账号标识、订阅等级和部分场景下的邮箱可能进入组件。结果由宿主用于向上游发起请求或提交 Asale 认证。请勿在请求正文中填写密钥。

在设置中可查看更新策略、模块版本、签名状态和 SHA-256。首次启动前可为服务配置 `ASALE_AUTO_UPDATE=off` 和 `ASALE_CLOAK=off`。前者关闭主程序后台更新，后者禁用闭源组件，相关卖出及认证功能将受限。自行编译的客户端不会被自动替换为官方二进制文件。
