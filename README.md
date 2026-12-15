# osu2malody-store

Allow [Malody V](https://malody.mugzone.net/) client to browse, search, and download osu!mania, osu!taiko and osu!catch beatmaps directly.

Built with Rust + [rosu-v2](https://github.com/MaxOhn/rosu-v2).

[中文文档](README_CN.md)

## Acknowledgments

This project is inspired by [flben233/OsuToMalodyServer](https://github.com/flben233/OsuToMalodyServer). Thanks to the original author for laying the groundwork for osu! → Malody bridging.

## Content

- [Usage](#usage)
- [Configuration](#configuration)
- [Download](#download)
- [Build from Source](#build-from-source)
- [Contribute](#contribute)
- [License](#license)

## Usage

0. Create an OAuth application at [osu! account settings](https://osu.ppy.sh/home/account/edit#new-oauth-application) (callback URL can be blank).

1. Download the latest release for your platform from [Releases](https://github.com/cheriu/Osu2MalodyBridge/releases).

2. Unzip and edit `application.yml` with your osu! API credentials:

   ```yaml
   malody:
     osu:
       clientID: 12345
       clientSecret: your-osu-oauth-secret
   ```

   Or use environment variables instead:
   ```bash
   export OSU_CLIENT_ID=12345
   export OSU_CLIENT_SECRET=your-osu-oauth-secret
   ```

3. Run the server:
   - **Linux**: `./osu2malody-store`
   - **Windows**: `osu2malody-store.exe`
   - **Termux**: `./osu2malody-store`

4. In Malody V, go to **Settings → Store → Custom Server**, enter the server's `public_base_url` (for example `http://localhost:8081` on the same device, or `http://<LAN-IP>:8081` from an Android device).

5. Enjoy!

## Configuration

Settings live in `application.yml`. These values can be overridden via environment variables: `CONFIG_PATH`, `OSU_CLIENT_ID`, `OSU_CLIENT_SECRET`, `SERVER_LISTEN_ADDR`, `SERVER_PORT`, and `SERVER_PUBLIC_BASE_URL`.

```yaml
server:
  listen_addr: "::"                 # bind address ("::", "0.0.0.0", "127.0.0.1")
  port: 8081                        # listen port
  public_base_url: "http://localhost:8081"  # required: public origin reachable by clients
  # tls_cert: /path/to/cert.pem     # TLS certificate
  # tls_key: /path/to/key.pem       # TLS private key

malody:
  server:
    api: 202310                     # server API version
    min: 202310                     # min client API version
    welcome: "Welcome!"             # welcome message
    tmp: ./Osu2Malody               # .osz cache directory
    max_osz_size: 10G             # max .osz cache size (default: 10G; 0 = unlimited).
    # verify_client_auth: false     # verify client uid/key signature
    # mirror: hinamizawa            # download mirror: hinamizawa, catboy, osudirect
    # chart_match: md5             # locate .osu in cached .osz: md5 (default) | beatmap_id
  osu:
    clientID:                       # osu! OAuth Client ID
    clientSecret:                   # osu! OAuth Client Secret
```

`chart_match: md5` (default) locates the `.osu` matching the osu! API checksum, keeping the advertised chart hash aligned with osu! API. `chart_match: beatmap_id` locates it by `BeatmapID` and is intended for mirrors whose `.osu` content differs from the osu! API checksum; the returned chart hash then matches the actual served mirror file.

### HTTPS

Set both `tls_cert` and `tls_key` to enable HTTPS.

### Reverse Proxy

`public_base_url` is required and defines the origin clients use for both store requests and file downloads. It is only checked for obvious format problems and logs a warning if it looks invalid; the server still starts, so ensure the value is reachable from clients. When running behind Nginx (or another proxy), set `listen_addr` to the local bind address and `public_base_url` to the externally reachable origin:

```yaml
server:
  listen_addr: "127.0.0.1"
  port: 8081
  public_base_url: "https://o2m.example.com"
```

### Client Auth

When `verify_client_auth: true`, the server checks that `key` is a valid RSA-SHA256 signature of `uid` and that `api` is at least `min`, rejecting forged or outdated requests.

## Download

[Releases](https://github.com/cheriu/Osu2MalodyBridge/releases)

Pre-built packages for Linux (x86_64), Android (arm64, run in Termux) and Windows (x86_64).

## Build from Source

```bash
git clone https://github.com/cheriu/Osu2MalodyBridge.git
cd Osu2MalodyBridge/
cargo build --release
# binary at: target/release/osu2malody-store
```

## Contribute

Welcome to open an [Issue](https://github.com/cheriu/Osu2MalodyBridge/issues/new) or Pull Request.

## License

[MIT](LICENSE)
