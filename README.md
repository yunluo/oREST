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
    └── orest.toml.example
```

1. 复制 `config\orest.toml.example` 为 `config\orest.toml`，至少修改：

   * `[db.<名称>]` 段的 `uri = "oracle://user:password@host:1521/service"`（EZConnect 或 TNS 别名，密码支持百分号转义）；
   * `[jwt]` 段的 `secret = "<足够长的随机串>"`（留空则只能匿名访问）。

2. 启动：

   ```powershell
   .\orest.exe config\orest.toml
   ```

   不带参数启动时，配置必须全部来自环境变量，例如
   `$env:PGRST_DB_URI = "oracle://api:secret@dbhost:1521/orclpdb"; .\orest.exe`
   ——这会创建一个名为 `main` 的数据库（等价于配置文件里的 `[db.main]`）。
   环境变量覆盖配置文件，变量名与 PostgREST 同名（`PGRST_DB_URI`、`PGRST_JWT_SECRET`、
   `PGRST_SERVER_PORT` 等），Oracle 专有项用 `OREST_*`。

3. 访问 `http://127.0.0.1:3000/<库名>` 获取该库的 OpenAPI 文档，
   `http://127.0.0.1:3000/<库名>/<表名>` 读取数据。**所有访问都带库名前缀**，
   没有无前缀的默认库。默认监听 `127.0.0.1:3000`，由 `[server]` 组调整。

4. 版本号：`.\orest.exe --version`。

发布包里的 `orest.exe` 已启用 `oracle` feature（纯 Rust 驱动，无需 Oracle Instant
Client，也不需要 `oci.dll`）。数据库不可达时进程仍会启动，HTTP 层返回 PGRST002/503，
后台持续重连，因此可以先把服务注册为 Windows 服务再等库就绪。

## 部署注意事项

* 内置安全默认值（按库可覆盖）：`max-rows` 默认 **1000**（不写时不再是全量返回——
  一条无 `WHERE` 的大表查询默认不会吃满进程内存），`statement-timeout` 默认
  **30000 毫秒**（失控的查询不会永久占住池连接）。两者显式写 `0` 表示取消限制；
  需要更大结果集的客户端应按需调高 `max-rows`，而不是关掉它。
* JWT 默认只接受 `Authorization: Bearer` 请求头。URL 查询参数 `?access_token=`
  （PostgREST 兼容）默认**拒绝**（PGRST304）——URL 里的 token 会留在浏览器历史、
  代理日志和 `Referer` 头里；确有需要时在 `[jwt]` 组设 `allow-query-token = true`
  显式打开。访问日志在 debug 级别也对 `access_token` 做了脱敏（`***`）。
  JWT secret 请使用至少 32 个随机字节（如 `openssl rand -base64 32`）——程序
  不校验强度，短 secret 可被暴力穷举。
* 数据库连接默认走 TCP 明文（口令与数据可见于网络）。传输加密需在 `uri` 的
  connect string 里写完整 TNS 描述符（`(PROTOCOL=TCPS)…`，配合驱动侧 wallet），
  或者把服务与库放在受控网段；程序不提供 wallet 配置项。
* OpenAPI 文档（`GET /<库名>`）对所有认证用户展示**连接用户**权限视角的完整
  元数据（表/列/例程），不按请求者的 JWT role 过滤；实际数据访问仍由数据库的
  `SET ROLE` + grants 把关。要求元数据也不可见时设
  `openapi-mode = "disabled"`。
* `verbose-errors = false` 只去掉响应里的 `details`/`hint` 字段，`message`
  仍保留 Oracle 原始错误文本（与 PostgREST 一致，客户端依赖它诊断）。要求
  message 也不含库结构信息时，只能自行在网关层改写。

## 数据库版本要求

启动时自动探测 Oracle 版本（`v$version`，读不到时退回 `product_component_version`），
并据此选择 SQL 方言：

* **12.2 及以上**（推荐）：完整功能。JSON 文档由数据库的 `JSON_OBJECT` 生成。
* **10.2 – 12.1**：表/视图的增删改查、过滤、排序、分页（`ROWNUM` 窗口）、
  `Prefer: count`、聚合与 `/rpc` 标量函数均可用；驱动侧带 10G 旧式密码验证器
  支持（`vendor/oracledb` 补丁，来自 DBear 项目）。
* 以下功能依赖 12.2+ 的 SQL JSON，在老版本上返回 400（PGRST127）并说明原因：
  资源嵌入（`select=子表(*)`）、spread select、`->`/`->>` JSON 路径过滤与排序。
  自定义查询脚本（`/_QUERIES`）的脚本体仍需自行产出 `pgrst_json` 列。
* 连接账号读不到任何一个版本视图时，按 12.2+ 方言处理并在日志中告警。

## 从源码构建

Windows 下需要 MSVC 目标（默认 `x86_64-pc-windows-msvc`）与 VS Build Tools 的链接器：

```powershell
cargo build --release --features oracle   # 产物: target\release\orest.exe
.\target\release\orest.exe .\config\orest.toml
```

`oracle` feature 是 Oracle 支持开关，默认关闭；**不带 `--features oracle` 构建出的
`orest.exe` 不含数据库驱动**，所有查询只会返回 PGRST002。

## 多数据库：一切都是命名库

配置文件是 TOML。**没有默认库**——每个数据库都是 `[db.<名称>]` 段，配置完整、
互相独立（自己的连接池、schema cache、Oracle 版本方言——例如 10g 老库与
19c 新库同进程共存），所有访问都带库名前缀：

```toml
[db.main]
uri = "oracle://api:secret@dbhost:1521/orclpdb"
schemas = ["API"]

[db.legacy]
uri = "oracle://scott:tiger@oldhost:1521/LEGACY"
schemas = ["MES"]
pool = 5
```

* `GET /<库名>`：该库的 OpenAPI 文档；
* `GET /<库名>/<表名>`、写方法、`/rpc/<过程名>`、`/_QUERIES/...`、
  `Prefer` 头、`Accept-Profile`：前缀之后与 PostgREST 语义一致；
* `disabled-methods = ["delete"]`（`[db.<名称>]` 组）按库禁用 HTTP 方法：
  被禁的方法在任何处理之前直接 405（PGRST117），OpenAPI 文档也不再列出；
* 库名大小写不敏感，不能叫 `rpc`、`_reload`、`_queries`；
* 段之间不继承：每个库把自己的键写全（未写的用内置默认值）。

`POST /_reload` 逐库重建：某个库失败时它保留旧代继续服务，其余库照常切换，
报告中以 `failed` 数组列出；从配置中删除的库立即停止服务。

## 自动化构建

`.github/workflows/release.yml` 在 Windows runner 上用 `--features oracle` 构建发布版：

* push 到 `main`、或手动 `workflow_dispatch`：构建并上传 zip 作为 Actions artifact；
* push `v*` 形式的 tag：构建并自动创建/更新同名 GitHub Release，附带该 zip。
