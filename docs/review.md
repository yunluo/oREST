# oREST 数据库安全审查（DBA 视角）

* 审查日期：2026-12-30
* 审查基线：提交 `d23346a`（v0.2.1）+ 工作区未提交的安全默认值改动（`?access_token=` 默认禁止 / `max-rows` 1000 / `statement-timeout` 30s）
* 审查方式：纯代码事实核对（rg 逐点定位），未连真实数据库
* 视角：数据库管理员（DBA）——关注 SQL 注入面、会话状态隔离、资源控制、权限模型、凭证管理、传输加密，而非常规的应用安全（CORS/HTTP 头等已在上一轮安全重审覆盖）

## 总评

代码层面的 SQL 注入面**逐点核对全部关闭**：不存在任何把请求值拼进 SQL 文本的路径，
值一律走绑定，标识符一律来自数据字典解析或白名单+引号转义。连接池的会话状态隔离
是 fail-close 设计（重置失败/回滚失败/panic 一律丢弃连接），角色与上下文不会跨请求
残留。资源限制（超时、行数、批量上限）默认开启。

主要风险不在代码而在**部署面**：传输加密（TCPS/wallet）在驱动层可用但配置层未
暴露，密码与数据默认明文过网；`verbose-errors` 默认 `true` 会把 Oracle 原始错误
（含表/列名等结构信息）发给客户端。这两项详见问题清单。

## 1. SQL 注入面（逐点核对）

| 进入 SQL 文本的来源 | 处理方式 | 依据 |
| --- | --- | --- |
| 过滤/排序/选择列表的列名 | 请求名必须在数据字典中解析成功（`resolve_column`），SQL 里用字典拼写 + 双引号转义 | `src/plan/read.rs:274`、`src/plan/read.rs:291` |
| 写路径（INSERT/UPDATE/UPSERT/DELETE）的列名 | body 列名必须匹配 `relation.columns`，未知列报错；表/列名来自 schema cache + `quote()` | `src/plan/write.rs:358`、`src/sql/write.rs:45` |
| 所有请求值（过滤值、body 值、rpc 参数、LIKE/正则模式） | 一律绑定占位符 `:n` | `src/sql/mod.rs`、`src/sql/read.rs:675` |
| 标识符引号转义 | `quote()`：`"` → `""` 成对转义 | `src/sql/ident.rs:8` |
| `Accept-Profile` 头（CURRENT_SCHEMA） | 必须匹配配置的 `schemas` 白名单；`ALTER SESSION SET CURRENT_SCHEMA` 前再做字符白名单 + 引号转义 | `src/server.rs:1542`、`src/db/session.rs:93` |
| `SET ROLE` 的角色值 | `DBMS_SESSION.SET_ROLE(:1)` 走绑定，值再做 `[A-Za-z0-9_$#]` 白名单 | `src/db/session.rs:79`、`src/db/session.rs:23` |
| `pre-request` 过程名 | 启动时校验（≤3 段纯标识符），请求时逐段 `quote()` | `src/db/session.rs:42`、`src/db/session.rs:61` |
| JSON 路径键（`->`/`->>`） | 键拼进 JSON path 字面量前单引号转义（`'` → `''`）；10g/12.1 直接拒绝（PGRST127） | `src/sql/read.rs:912`、`src/sql/read.rs:622` |
| LIKE 模式 | 值绑定；仅 `*` → `%`（PostgREST 语义）。`%`/`_` 通配符客户端可控——这是声明一致的行为而非注入，性能面由 `statement-timeout` 兜底 | `src/sql/read.rs:853` |
| `REGEXP_LIKE` 正则 | 值绑定；复杂度无上限（2026-12-30 拍板不做，由 30s 超时兜底） | `src/sql/read.rs:684` |
| `/rpc` 例程与参数名 | 例程来自 schema cache；参数名在服务端按字典匹配，未知参数 PGRST202；OUT/IN OUT/REF CURSOR 拒绝（PGRST127） | `src/sql/rpc.rs:154`、`src/sql/rpc.rs:116` |
| 自定义查询脚本占位符 | 仅 5 种：`{{bind}}`/`{{bindList}}`（绑定）、`{{ident}}`/`{{order}}`（字符白名单+quote，≤3 段、≤128 字符）、`{{limit}}`（数字，size ≤ 10000）；**没有把请求值贴进 SQL 文本的占位符** | `src/queries/mod.rs:6`、`src/queries/mod.rs:60` |
| `IN` 列表/批量绑定 | `MAX_IN_LIST = 1000`；脚本 `{{bindList}}` 总绑定数上限 1000 | `src/sql/mod.rs:221`、`src/queries/mod.rs:60` |
| 请求体大小 | axum 默认 2MB 限制生效 | 上一轮审查已确认 |

**结论：无注入路径。** 唯一由客户端文本直接进入 SQL 字符串字面量的是 JSON 路径键
（已转义单引号，最坏情况只能改变 JSON path 的寻址语义，且列必须是 JSON 类型）。

## 2. 会话状态隔离与连接池（fail-close 核对）

每个请求的会话生命周期（`src/db/oracle.rs:200`、`src/db/oracle.rs:421`）：

1. 取连接 → `set_call_timeout`（statement-timeout）→ NLS 固定块（在事务外，
   避免 `ALTER SESSION` 隐式 commit 波及请求事务，`src/db/oracle.rs:232`）；
2. 事务 `BEGIN` → 角色启用（`SET_ROLE`）/ CURRENT_SCHEMA / OREST 上下文 /
   pre-request → 业务语句；
3. 归还前 `reset`：`SET_ROLE('NONE')` + `CLEAR_CONTEXT('OREST')`（仅
   `jwt-context` 开启时）+ `CURRENT_SCHEMA` 还原默认 schema；
4. **任一失败即丢弃连接**：重置失败不回池、回滚失败不回池、worker panic 被
   `catch_unwind` 捕获后不回池；丢弃的连接挂到 `discarded` 列表，随池整代替换销毁
   （`src/db/oracle.rs:364`）。

* `CURRENT_SCHEMA` 只影响名字解析，**不改变任何权限**——真正的权限边界是
  连接用户 + `SET ROLE`，这依赖 DBA 侧的 grants（见第 8 节）。
* 角色每请求重新启用、归还前强制 `SET_ROLE('NONE')`，角色不跨请求残留；
  上下文（`SYS_CONTEXT('OREST')`）每请求覆盖、归还前清除。
* 池有 `ping_interval` 健康检查与整代回收（lifetime/idletime），断连不会被复用。

**结论：fail-close 完整，无状态泄漏路径。**

## 3. 资源限制（DoS 防护，2026-12-30 落地的默认值）

| 限制 | 默认 | 依据 |
| --- | --- | --- |
| `statement-timeout`（驱动 `set_call_timeout`，每请求设置） | 30000 ms（显式 `0` 禁用） | `src/db/oracle.rs:228`、`src/config.rs:166` |
| `max-rows`（应用层截断） | 1000（显式 `0` 不限） | `src/config.rs:161` |
| 查询脚本 `{{limit}}` 页大小上限 | 10000 | `src/queries/mod.rs:44` |
| 连接池并发 + 获取超时 | 默认 10 连接 / 10s 超时 → PGRST003 | `src/db/oracle.rs:260` |
| 单语句绑定数 | 1000 | `src/sql/mod.rs:221` |
| 请求体 | 2MB | axum 默认 |

DBA 视角提醒：这些限制**全部在应用层**，Oracle 侧没有联动。`statement-timeout = 0`
与 `max-rows = 0` 是显式选择，文档已标注；重负载批处理应走专用通道（如
Data Pump / SQL*Loader / 离线作业），不应通过 REST API 大批量拉取。

## 4. 认证与权限模型

* JWT HS256；secret 留空 = 只能匿名（带 token 报 PGRST300）；签名有效但无 role
  claim 且未配 `anon-role` → **PGRST302 拒绝**（fail-close，不会以连接用户身份执行）。
* `?access_token=` 查询参数**默认禁止**（401 PGRST304），需显式
  `allow-query-token = true` 才恢复 PostgREST 兼容行为——URL token 会留在浏览器
  历史、代理日志与 `Referer` 头。
* `anon-role` 的角色必须是授予连接用户的**非默认角色**（`SET ROLE` 才能启用），
  示例配置已注明；归还前 `SET_ROLE('NONE')` 复位。
* OpenAPI 文档展示连接用户视角的全量元数据，不按请求者 JWT role 过滤
  （2026-12-30 拍板暂不做）；实际数据访问由数据库 grants + `SET ROLE` 把关，
  要求元数据不可见时设 `openapi-mode = "disabled"`。
* `POST /_reload` 不设 `reload-token` 时端点不存在；`queries-restrict` 缺
  jwt-secret 时整个查询脚本功能禁用（fail close）。

## 5. 凭证、日志与错误信息

* **日志**：请求 URI 进入日志的唯一出口是 tower-http span，`sanitized_uri` 把
  `access_token` 参数（ignore-case）脱敏为 `***`；启动日志只打监听地址，不打印
  配置/URI/密码；连接池与 schema-cache 的错误日志是驱动错误文本，不含凭证。
* **凭证存放**：TOML 配置文件中的明文密码（`percent_decode` 支持百分号转义，
  `src/config.rs:96`）——文件权限（NTFS ACL）是运维责任；纯 env 部署时
  `PGRST_DB_URI` 密码在进程环境里可见，容器场景应使用编排层的 secrets。
* **错误信息**：`verbose-errors` **默认 `true`**——响应含 `details`/`hint`
  （Oracle 原始 ORA 文本，常带表/列名等结构信息）。设为 `false` 只去掉
  `details`/`hint`，`message` 仍保留 Oracle 原始文本（与 PostgREST 一致，
  2026-12-30 拍板保持现状）；要求 message 也不含结构信息时只能网关层改写。
* 查询串解析失败时错误 message 会**回显原始输入**（`failed to parse … ({input})`），
  进入 HTTP 响应与日志——JSON 序列化使 XSS 风险很低，但输入长度未截断（见 P3-2）。

## 6. 传输加密（TCPS）——本次审查的主要缺口

* vendored 驱动（oracledb 26.0.0-beta.6）**支持 TCPS 协议与 wallet**：
  `uses_tcps()`（`vendor/oracledb/src/config/connect_options.rs:222`）、
  `set_wallet_location`/`set_wallet_password`（`vendor/oracledb/src/config/pool_config.rs:291`）。
* 但 oREST 的配置层没有暴露这些能力：`DbUri::parse` 只拆
  `user/password/connect_string`（`src/config.rs:79`），`pool_config` 只传
  凭证 + connect string + 池参数（`src/db/oracle.rs:133`），**没有 wallet 配置项**。
  `oracle://user:pw@host:port/service` 形态默认走 TCP 明文。
* 影响：**口令与业务数据默认明文过网**。
* **处置（2026-12-30 用户拍板：不加 wallet 配置项）**：connect_string 原样透传，
  需要加密时由部署侧在 `uri` 里写完整 TNS 描述符（`(PROTOCOL=TCPS)…`，配合驱动
  侧 wallet 文件）——该路径**未经真库验证**；否则把服务与库放在受控网段。
  README 已补充传输加密部署要求。Oracle 侧原生网络加密（NNE）在老版本默认
  协商不加密，**不能默认依赖**。

## 7. 问题清单

* **P2-1 TCPS/wallet 未暴露**（第 6 节）：传输加密不可配置，密码与数据明文过网。
  **2026-12-30 用户拍板：不加 wallet 配置项**——部署侧缓解（TNS 描述符或网段隔离），
  README 已标注。
* **P2-2 vendored beta 驱动 + 10g 未真库验证**：`oracledb 26.0.0-beta.6` 带 10G DES
  验证器补丁，SQL 方言（ROWNUM 窗口、`all_tab_cols` 等）未在真实 10g/19c 上
  spike 验证——这是项目既有待办，DBA 视角强调：**未验证前不应进生产**。
* **P3-1 LIKE 通配符 `%`/`_` 客户端可控**：与 PostgREST 语义一致（拍板保持）；
  全表前导通配符扫描靠 30s 超时兜底。老库吞吐敏感时建议 DBA 侧对热点大表建
  函数索引或限制访问。
* **P3-2 查询串解析错误回显原始输入且不截断**：**已修**——`QpError` 与全部
  解析错误 message 统一经 `query::parser::echo`（100 字符、按字符边界截断 +
  省略号，`src/query/parser.rs:16`），覆盖 select/filter/order/logic/tree path/cast。
* **P3-3 `verbose-errors` 默认 `true`**：默认向客户端暴露 Oracle 错误细节
  （含结构信息）。已拍板保持（PostgREST 一致），部署敏感环境时应显式关闭并知悉
  message 仍保留原始文本。
* **P3-4 JWT secret 无强度校验**：**已文档化**——README 与示例配置注明
  "至少 32 个随机字节"（程序不校验强度，短 secret 可被暴力穷举）。
* **P3-5 无数据库操作审计**：oREST 只有 HTTP 访问日志（脱敏 URI + latency），没有
  按角色/语句级别的 DB 审计；依赖 Oracle 侧审计能力（见第 8 节）。

## 8. Oracle 侧部署建议（DBA 行动清单）

1. **专用连接用户**：只授予 exposed schemas 的
   `SELECT/INSERT/UPDATE/DELETE`，不授予 DDL/系统权限；用户默认 schema 即暴露 schema
   （`schemas` 未写时取用户名大写）。
2. **角色**：`GRANT <role> TO <user>` 且该角色**不是默认角色**
   （`ALTER USER <user> DEFAULT ROLE NONE`），oREST 通过 `DBMS_SESSION.SET_ROLE`
   按请求启用；匿名请求回落为无角色（或 `anon-role` 配置的非默认角色）。
3. **VPD/FGA**：`jwt-context = true` 时每个请求把 JWT claims 发布到
   `SYS_CONTEXT('OREST','request.jwt.claims')`，可直接写 VPD 策略做行级过滤；
   创建 context 前需 `CREATE CONTEXT OREST USING <schema>.<procedure>`。
4. **审计**：对连接用户开统一审计（登录/失败登录/DDL 尝试），敏感表用 FGA；
   oREST 自身只提供 HTTP 层日志。
5. **资源**：考虑 Resource Manager 或 Profile 对连接用户限制 CPU/会话数，作为
   应用层 `statement-timeout` 之外的兜底（10g 老库尤其值得）。
6. **网络**：优先 TCPS（`uri` 里写 `(PROTOCOL=TCPS)…` TNS 描述符，见 P2-1 的
   拍板说明，该路径未经真库验证）；否则至少保证应用与库之间的网络隔离。
   `[server] host` 默认 `127.0.0.1`，对外暴露是显式配置。
7. **配置文件**：`orest.toml` 含明文密码与 JWT secret，收紧 NTFS ACL；
   容器/env 部署用编排层 secrets。

## 9. 没查什么（与最大风险）

* **没连真实数据库**：全部结论来自代码核对；TCPS 连接串路径、10g 真实行为
  （ROWNUM 分页、`all_tab_cols` 字典查询、DES 验证器）均未实测。
* **没重审 vendored 驱动补丁 diff**：只确认 10G 验证器补丁范围与 TCPS/wallet
  API 存在，未逐行审计 vendor 代码。
* **没审 Release 产物供应链**：GitHub Actions runner、zip 构建、依赖锁定之外的
  构建环境不在本次范围。
* **最大风险**：P2-1——如果按示例配置（`oracle://…@host:1521/service`）部署在
  非隔离网络上，口令与全部业务数据是明文传输的。请把应用与库之间放在受控网段
  （或自行验证 TNS 描述符 TCPS 路径）。
