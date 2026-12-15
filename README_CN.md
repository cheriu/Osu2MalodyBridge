# osu2malody-store

让 [Malody V](https://malody.mugzone.net/) 客户端可以直接浏览、搜索和下载 osu!mania，osu!taiko和 osu!catch 谱面。

基于 Rust + [rosu-v2](https://github.com/MaxOhn/rosu-v2) 构建。

[English](README.md)

## 致谢

本项目灵感来源于 [flben233/OsuToMalodyServer](https://github.com/flben233/OsuToMalodyServer)，感谢原作者的杰出工作。

## 目录

- [使用](#使用)
- [配置](#配置)
- [下载](#下载)
- [构建](#构建)
- [贡献](#贡献)
- [许可证](#许可证)

## 使用

0. 在 [osu! 账户设置](https://osu.ppy.sh/home/account/edit#new-oauth-application) 创建 OAuth 应用（回调 URL 可留空）。

1. 从 [Releases](https://github.com/cheriu/Osu2MalodyBridge/releases) 下载对应平台的压缩包。

2. 解压，编辑 `application.yml` 填入 osu! API 凭证：

   ```yaml
   malody:
     osu:
       clientID: 12345
       clientSecret: 你的 osu-client-secret
   ```

   也可通过环境变量设置（无需修改配置文件）：
   ```bash
   export OSU_CLIENT_ID=12345
   export OSU_CLIENT_SECRET=你的 osu-client-secret
   ```

3. 运行服务器：
   - **Linux**: `./osu2malody-store`
   - **Windows**: `osu2malody-store.exe`
   - **Termux**: `./osu2malody-store`

4. 在 Malody V 中，进入 **设置 → 谱面商店 → 自定义服务器**，填入服务的 `public_base_url`（同设备运行可用 `http://localhost:8081`，Android 跨设备访问需用 `http://<局域网IP>:8081`）。

5. 开始游玩！

## 配置

配置位于 `application.yml` 中。以下配置项可通过环境变量覆盖：`CONFIG_PATH`、`OSU_CLIENT_ID`、`OSU_CLIENT_SECRET`、`SERVER_LISTEN_ADDR`、`SERVER_PORT`、`SERVER_PUBLIC_BASE_URL`。

```yaml
server:
  listen_addr: "::"                 # 监听地址 ("::"、"0.0.0.0" 或 "127.0.0.1")
  port: 8081                        # 监听端口
  public_base_url: "http://localhost:8081"  # 必需：客户端可访问的公开地址
  # tls_cert: /path/to/cert.pem     # HTTPS 证书
  # tls_key: /path/to/key.pem       # HTTPS 密钥

malody:
  server:
    api: 202310                     # 服务器 API 版本
    min: 202310                     # 最低客户端 API 版本
    welcome: "Welcome!"             # 欢迎语
    tmp: ./Osu2Malody               # .osz 缓存目录
    max_osz_size: 10G             # .osz 缓存大小上限 (默认: 10G; 0 = 不限)。
    # verify_client_auth: false     # 是否验证客户端 uid/key 签名
    # mirror: hinamizawa            # 下载镜像: hinamizawa, catboy, osudirect
    # chart_match: md5             # 在缓存的 .osz 中定位 .osu 的方式: md5 (默认) | beatmap_id
  osu:
    clientID:                       # osu! OAuth Client ID
    clientSecret:                   # osu! OAuth Client Secret
```

`chart_match: md5`（默认）按 osu! API 的 checksum 查找 `.osu`，使返回的 chart hash 与 osu! API 对齐。`chart_match: beatmap_id` 按 `BeatmapID` 查找，适用于镜像 `.osu` 内容与 osu! API checksum 不一致的情况；此时返回的 chart hash 会对齐实际提供的镜像文件。

### HTTPS

同时设置 `server.tls_cert` 和 `server.tls_key` 即可启用 HTTPS。

### 反向代理

`public_base_url` 为必填项，决定客户端访问商店和下载文件使用的公开地址。启动时只做明显的格式检查，疑似非法时仅输出 warning，服务器仍会启动，请自行确保该地址可被客户端访问。放在 Nginx 等反向代理后面时，将 `listen_addr` 设为本地监听地址，并将 `public_base_url` 设为外部可访问地址：

```yaml
server:
  listen_addr: "127.0.0.1"
  port: 8081
  public_base_url: "https://o2m.example.com"
```

### 客户端验证

当 `verify_client_auth: true` 时，服务器会验证 `key` 是否是 `uid` 的有效 RSA-SHA256 签名，并检查 `api` 不低于 `min`，拒绝伪造或版本过旧的请求。

## 下载

[Releases](https://github.com/cheriu/Osu2MalodyBridge/releases)

提供 Linux (x86_64), Android (arm64, 在 Termux 中运行) 和 Windows (x86_64) 预编译包。

## 构建

```bash
git clone https://github.com/cheriu/Osu2MalodyBridge.git
cd Osu2MalodyBridge/
cargo build --release
# 二进制位于: target/release/osu2malody-store
```

## 贡献

欢迎提交 [Issue](https://github.com/cheriu/Osu2MalodyBridge/issues/new) 或 Pull Request。

## 许可证

[MIT](LICENSE)
