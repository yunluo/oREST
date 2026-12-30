# 自定义查询脚本与重载（`/<库名>/_QUERIES`、`POST /_reload`）

本文记录 oREST 的“让用户写 SQL”能力：设计取舍、模板语言、权限模型、错误码，以及配置/schema cache 的重载机制。

oREST 没有默认库：每个数据库都是 `[db.<名称>]` 段，脚本路径一律是
`GET /<库名>/_QUERIES/{location}/{name}`；`POST /_reload` 是进程级端点，重建全部库。
下文示例省略库名前缀。

当前实现是 **Phase 1：只读脚本**。写脚本（`.write.sql` / `.update.sql` / `.delete.sql`）、数据库表存储、`/_QUERIES/registry` 管理口均未实现，本文在第 4 节说明它们的既定方向，避免以后走样。

---

## 1. 借鉴自 pREST 的机制

pREST（`prest/prest`，v2）的“custom queries”是一套 SQL 模板脚本 + 两条存储路径 + 一条固定路由。以下机制被采用：

| 机制 | pREST 出处 | oREST 的做法 |
| --- | --- | --- |
| **动词 → 文件名后缀**：一个脚本名对应四种 HTTP 语义 | `adapters/postgres/script_verbs.go`（`.read.sql`/`.write.sql`/…） | 只有 `.read.sql`（`queries::SCRIPT_SUFFIX`），`GET`/`HEAD` 执行；其余动词在 Phase 2 加同名后缀 |
| **location 命名空间**：`queries/<location>/<name>.read.sql`，URL 与磁盘一一对应 | `controllers/script.go` 的路径拼接 + `router.go` 的 `/_QUERIES/{location}/{script}` | 完全一致：`GET /_QUERIES/{location}/{name}` |
| **默认拒绝的脚本 ACL**：`queries.restrict` + 规则表 + `read/write/delete` 权限 | `access/acl.go`、`config/queries.go` | `queries-restrict` + `queries-scripts`，默认拒绝，`*` 通配；Phase 1 只有“可执行”一种权限 |
| **错误分层**：客户端只拿到安全摘要，细节进日志，不回显用户值 | `controllers/script.go`（`could not parse script ..., check your prest logs`） | `PGRSTX01/02/03` 三类摘要；被拒绝的参数值、模板内容、ORA 原文都不回显 |
| **行数封顶**：无论脚本怎么写，框架都兜一层上限 | `cappedAggregate` + `max_rows` 预算 | `db-max-rows` 未在脚本内分页时由外层 `FETCH` 兜底 |
| **路径安全**：目录逃逸 + 符号链接逃逸 | `adapters/postgres/script_runner.go` | 段校验 + `canonicalize` 后必须仍在 `queries-path` 内 |

## 2. 明确不借鉴的部分

| 不借鉴 | 原因 |
| --- | --- |
| `text/template` 与 `{{.value}}` 任意内插 | 模板里的值直接进 SQL 文本，必须靠“渲染后词法复核”补救 |
| 事后词法复核（`template/position.go` 的 `placeValues`，约 800 行 SQL 词法器 + `\x00` 标记） | 这是“允许内插”的代价：标记落在引号/注释/`LIMIT`/`FROM` 后各有一套规则，规则越多越难证明其完备。oREST 在语法层就不提供内插，因此不需要它 |
| 每请求 `os.ReadFile` | oREST 用 `(mtime, size)` 缓存：启动时全量编译，请求时 `stat` 变化才重读 |
| Go plugin（`/_PLUGIN/{file}/{func}`） | 仅非 Windows 可用，且与单文件部署形态冲突 |
| `sqlList` 绑定 `$n` 但 `limitOffset` 拼字面量 | oREST 的 `{{limit:...}}` 生成的是经过校验的整数，两侧语义一致即可；不引入字面量拼接 |

## 3. 模板语言（窄 DSL）

脚本必须以**单条** `SELECT` 或 `WITH` 开头，允许一个结尾分号；`BEGIN...END`、DDL、多语句在编译期被拒绝（`check_read_statement`）。

| 助手 | 产物 | 说明 |
| --- | --- | --- |
| `{{bind:name}}` | `:1` | 取 `name` 的第一次出现；缺失 → `PGRSTX02` |
| `{{bindList:name}}` | `(:1, :2, …)` | 每个 `name=` 一次绑定；重复参数即多元素，缺参 → `PGRSTX02` |
| `{{ident:name}}` | `"COL"` / `"TABLE"."COL"` | 至多 3 段，每段 `[A-Za-z][A-Za-z0-9_$#]*`、≤128；不合法 → `PGRSTX02` |
| `{{order:name}}` | `"A" DESC NULLS LAST, "B"` | 逗号分隔，≤10 项；项语法 `col[.asc|.desc][.nullsfirst|.nullslast]` |
| `{{limit:page,size}}` | `OFFSET n ROWS FETCH NEXT m ROWS ONLY` | `page` ≥ 1（默认 1），`size` 默认 `min(50, db-max-rows)`、上限 10000、不得超过 `db-max-rows`；`size=0` 拒绝 |

示例（`queries/reports/active.read.sql`）：

```sql
SELECT JSON_OBJECT(
         'ID'    VALUE t."ID",
         'TITLE' VALUE t."TITLE"
         RETURNING CLOB
       ) AS "pgrst_json"
  FROM "API"."TODOS" t
 WHERE t."TITLE" LIKE {{bind:title}}
   AND t."ID" IN {{bindList:ids}}
 ORDER BY {{order:sort}}
 {{limit:page,size}}
```

调用：

```
GET /_QUERIES/reports/active?title=%25urgent%25&ids=1&ids=2&sort=id.desc&page=2&size=20
```

渲染结果（绑定值从不进入 SQL 文本）：

```sql
... WHERE t."TITLE" LIKE :1 AND t."ID" IN (:2, :3) ORDER BY "id" DESC
    OFFSET 20 ROWS FETCH NEXT 20 ROWS ONLY
```

规则：

- 除上表五个助手外没有其他语法；`{{.x}}`、`{{x}}`、`{{bind}}` 都是编译期错误。
- 未闭合/多余的花括号、空脚本都是编译期错误。
- 所有错误信息只报**参数名**，不回显参数值。
- 参数名区分大小写，首字符为字母或下划线，其余允许字母、数字、`_`、`.`、`-`，长度 ≤ 64。

## 4. Oracle 侧取舍

**结果集必须是一列 `pgrst_json`。** PostgreSQL 有 `row_to_json`，Oracle 没有等价物，所以 oREST 不去拆解任意结果集，而是要求脚本自己产出 JSON 文档（`JSON_OBJECT(... RETURNING CLOB) AS "pgrst_json"`）。这与读路径“每行一个 JSON 文档”的约定一致，`DbSession::fetch` 无需改动。返回的不是 JSON 文档时请求以 `PGRSTX02` 失败，而不是吐出畸形响应体。备选方案（先 `describe` 结果列，再按元数据生成 `JSON_OBJECT`）需要驱动暴露列元数据，留作后续增强。

**行数封顶。** 脚本用了 `{{limit:...}}` 就由它自己限定；没用时由外层兜底：

```sql
SELECT * FROM (
  <脚本>
) "OREST_QUERY" FETCH NEXT <db-max-rows> ROWS ONLY
```

代价是：没有 `{{limit}}` 的脚本，被截断的那部分**顺序不保证**。需要确定性结果的脚本应使用 `{{limit:...}}`（或自己写 `ORDER BY ... FETCH`，两者都不再被外层包裹）。`db-max-rows` 未设置时不做封顶。

**参数类型。** 所有请求值以 `VARCHAR2` 绑定（`BindValue::Text`），数字/日期依赖 Oracle 隐式转换；需要强类型时由脚本显式 `TO_NUMBER`/`TO_DATE` 转换，不在框架里猜。

**写脚本（Phase 2 方向）。** 一个动词一条语句，禁用 `BEGIN...END`、DDL、多语句；`rows_affected` 直接取驱动返回的 affected。不复制 pREST 的“CTE 包裹 DML 取 count”技巧——Oracle 没有 DML-in-CTE；`MERGE`/`INSERT ALL` 的 affected 语义不一致，届时这些形式要么拒绝，要么不输出 `Content-Range`。

## 5. 配置项

以下键位于 `[queries]` 组（`[server]` 组含 `reload-token`）；环境变量覆盖同名顶层键，仅作用于默认库。

| 配置 | 环境变量 | 默认 | 说明 |
| --- | --- | --- | --- |
| `queries.path` | `PGRST_QUERIES_PATH` | 无（功能关闭） | 脚本根目录；必须存在且可读，否则关闭并告警 |
| `queries.restrict` | `PGRST_QUERIES_RESTRICT` | `false` | 打开后默认拒绝；需要 `jwt.secret`，否则整个查询脚本功能禁用（fail close），`/_QUERIES` 一律 404 |
| `queries.scripts` | `PGRST_QUERIES_SCRIPTS` | 空 | TOML 数组的 `location/name`，`*` 匹配任意段；段字符集与 URL 一致，写错在启动时报错 |
| `server.reload-token` | `PGRST_SERVER_RELOAD_TOKEN` | 无（端点不存在） | `POST /_reload` 的共享密钥，见第 8 节 |

`queries.path` 未设置时，`/_QUERIES/...` 一律 404（不暴露“功能是否部署”的差异）。

## 6. 权限三层模型

1. **HTTP 层**：JWT → 角色（无 token 时用 `db-anon-role`）；`queries-restrict` 打开时，`queries-scripts` 未列出的脚本返回 `PGRSTX03`。脚本不存在与不允许对外都表现为“不可用”，不泄漏目录内容。
2. **会话层**：与表路由相同的会话设置——`SET ROLE`、`ALTER SESSION SET CURRENT_SCHEMA`、可选 `SYS_CONTEXT('OREST', ...)` 写 JWT claims。因此 VPD/RLS、会话级审计对脚本**同样生效**。
3. **数据库层**：对象权限、VPD、统一审计是最终边界。脚本不是绕过权限的通道，最坏等价于“用同一会话手写同样的 SQL”。

不做的检查：不解析脚本引用了哪些表/列（成本高、误报多，且 VPD 已是最终边界）。只做首关键字与单语句校验。

## 7. 错误码

| 码 | HTTP | 场景 |
| --- | --- | --- |
| `PGRSTX01` | 404 | 脚本不在 `queries-path` 中，或路径段非法（含 `..`、分隔符） |
| `PGRSTX02` | 400 | 脚本读取/编译失败；缺参；参数类型非法；`ident`/`order` 值非法；`size` 越界 |
| `PGRSTX03` | 403 | `queries-scripts` 不允许 |
| `PGRSTX04` | 403 | `/_reload` 未带正确的 `X-OREST-Reload-Token` |
| `PGRSTX05` | 500 | 重载失败（配置无法解析/新代构建失败），旧代继续服务 |
| `PGRST002` | 503 | 数据库不可用（含脚本执行） |
| `PGRST117` | 405 | 方法不允许（脚本只接受 GET/HEAD） |

执行期数据库错误沿用现有 `ORA-xxxxx → HTTP` 映射（如 `ORA-00001 → 409`、`ORA-00942 → 404`），**不**像 pREST 那样把脚本错误一律压成 400。

`PGRSTXnn` 是 oREST 自有扩展码：PostgREST 没有对应特性，不能也不应借用它的码。

## 8. 与 schema cache、OpenAPI 的关系

- 脚本**不进** `SchemaCache` 的 `Relation`/`Relationship`，而是独立的 `Queries`（`HashMap<(location,name), (path, (mtime,size), CompiledScript)>`）。理由：脚本不是可嵌入、可筛选的资源，混进去会污染 read plan 与关系推断。
- 启动时扫描并编译全部脚本，单个失败只跳过并告警，不影响启动；请求时 `stat` 到 `(mtime, size)` 变化才重编译，所以改文件不必重启（也不需要文件监听）。
- 根路径 OpenAPI 会为每个**ACL 允许**的脚本生成 `/_QUERIES/{location}/{name}` 条目（`get`，响应为对象数组）。脚本的参数由脚本自己决定，无法静态获知，因此不声明 `parameters`。
- 脚本引用的表/列不做静态校验；对象被改名后，运行期会以 `ORA-00942` 映射的错误暴露。

## 9. 重载：代际切换（`POST /_reload`）

**模型。** 运行状态是 `Generation`：`config`（解析后的配置）、`auth`（JWT 校验器）、`schema`（schema cache 快照）、`queries`（脚本表）、`db`（连接池）。全部不可变，以 `Arc` 共享。

- 请求开始时取一次 `Arc<Generation>`，整个请求都用它；切换只改 `RwLock<Arc<Generation>>` 里的一次赋值。
- 切换期间在跑的请求继续用旧代；旧代（连同旧连接池）在最后一个引用释放时才关闭。
- 新代构建失败（配置解析失败、连不上库、schema 载入失败）→ 新代被丢弃，**旧代原样继续服务**，接口返回 `PGRSTX05`/`PGRST002`，不会出现半新半旧。

**触发方式。** Windows 没有 SIGHUP，也没有可移植的信号语义，因此用受鉴权的管理端点：

```powershell
curl.exe -sS -X POST http://127.0.0.1:3000/_reload `
  -H "X-OREST-Reload-Token: $env:OREST_RELOAD_TOKEN"
```

返回：

```json
{"generation":2,"relations":42,"routines":7,"scripts":3}
```

- 未配置 `server-reload-token` 时端点不存在（404）；token 不匹配返回 `PGRSTX04`。比较是常量时间。
- 重载会重新读取启动时使用的配置文件，并叠加环境变量；因此改配置、改 schema、改脚本（新增/删除文件）都走同一条路径。
- **重启项**：`server-host`、`server-port`、`server-cors-allowed-origins` 在路由器构建时生效，重载不会改变监听地址与 CORS，需要重启进程。`log-level` 已在启动时初始化，同样不重设。数据库、JWT、`queries-*` 等其余配置随新代生效。
- 启动时数据库不可用：先以“空 cache + `PGRST002`”的代际起服务，后台每 5 秒走同一套 `reload()`，成功后自动升级到正常代际。

## 10. 定位与风险

- **API 面从“数据”变成“代码”。** PostgREST 的价值是“schema 即 API、可审计”；自由 SQL 绕过 schema cache，字段级授权与 OpenAPI 形状不再有保证。因此默认关闭，且只读优先。
- **与 `/rpc` 重叠。** Oracle 已有 PL/SQL 包/过程，能用包解决的应优先用包（权限、依赖、版本都在库里）。脚本的合理场景是“临时报表/复杂只读查询”，不要做成第二套业务 API。
- **JSON 形状由脚本作者负责。** 列名大小写、日期/数字格式可能与通用 CRUD 不一致；OpenAPI 无法承诺结构。Phase 2 若引入 `describe` 方案可缓解。
- **顺序不确定性。** 外层封顶的 `FETCH` 不保证保留内层顺序（见第 4 节）；文档与模板都引导使用 `{{limit:...}}`。
- **`ident`/`order` 是结构参数。** 它们只做字符集校验 + 引号化，不做 cache 校验（脚本可能引用未暴露给 API 的对象）。这两个通道是剩余注入面的全部，禁止再增加“原始 SQL 片段”类参数。
- **重载的代价。** 每次重载都会新建连接池并完整重读 schema；数据库不可达时重载失败（按设计保留旧代）。高频重载会反复建立连接，应作为运维动作而非每请求行为。
