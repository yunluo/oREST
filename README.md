# oREST

PostgREST 风格的 Oracle Database REST API 服务（Rust 实现）。设计说明见
[docs/design.md](docs/design.md)。

## 从发布包运行（Windows x64）

发布包解压后的结构：

```text
orest-<版本>-x86_64-pc-windows-msvc\
├── orest.exe
├── README.md
└── config\
    └── orest.conf.example
```

1. 复制 `config\orest.conf.example` 为 `config\orest.conf`，至少修改：

   * `db-uri = "oracle://user:password@host:1521/service"`（EZConnect 或 TNS 别名，密码支持百分号转义）；
   * `jwt-secret = "<足够长的随机串>"`（留空则只能匿名访问）。

2. 启动：

   ```powershell
   .\orest.exe config\orest.conf
   ```

   不带参数启动时，配置必须全部来自环境变量，例如
   `$env:PGRST_DB_URI = "oracle://api:secret@dbhost:1521/orclpdb"; .\orest.exe`。
   环境变量覆盖配置文件，变量名与 PostgREST 同名（`PGRST_DB_URI`、`PGRST_DB_SCHEMAS`、
   `PGRST_JWT_SECRET`、`PGRST_SERVER_PORT` 等），Oracle 专有项用 `OREST_*`。

3. 访问 `http://127.0.0.1:3000/` 获取 OpenAPI 文档，`http://127.0.0.1:3000/<表名>`
   读取数据。默认监听 `127.0.0.1:3000`，由 `server-host` / `server-port` 调整。

4. 版本号：`.\orest.exe --version`。

发布包里的 `orest.exe` 已启用 `oracle` feature（纯 Rust 驱动，无需 Oracle Instant
Client，也不需要 `oci.dll`）。数据库不可达时进程仍会启动，HTTP 层返回 PGRST002/503，
后台持续重连，因此可以先把服务注册为 Windows 服务再等库就绪。

## 从源码构建

Windows 下需要 MSVC 目标（默认 `x86_64-pc-windows-msvc`）与 VS Build Tools 的链接器：

```powershell
cargo build --release --features oracle   # 产物: target\release\orest.exe
.\target\release\orest.exe .\config\orest.conf
```

`oracle` feature 是 Oracle 支持开关，默认关闭；**不带 `--features oracle` 构建出的
`orest.exe` 不含数据库驱动**，所有查询只会返回 PGRST002。

## 自动化构建

`.github/workflows/release.yml` 在 Windows runner 上用 `--features oracle` 构建发布版：

* push 到 `main`、或手动 `workflow_dispatch`：构建并上传 zip 作为 Actions artifact；
* push `v*` 形式的 tag：构建并自动创建/更新同名 GitHub Release，附带该 zip。
