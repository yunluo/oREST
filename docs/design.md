# oREST 落地方案（PostgREST 行为对齐 → Oracle / Rust / Windows）

本文是 oREST 的总体设计说明：现状、技术选型、PostgREST 行为到 Oracle 的映射、已搭好的工程骨架、里程碑与
Windows 部署要点。行为对齐依据本机参考源码 `D:\Python_Work\ref\postgrest`
（`postgrest.cabal` 为 19 开发版，`CHANGELOG` 中最新发布为 18.0）。

## 1. 仓库现状

| 项目 | 现状 |
| --- | --- |
| 代码 | 空仓库，仅有 `.git`（无任何提交），**不存在** 已有的 Python 或其他语言实现 |
| 文档 | 无 |
| 工具链 | `rustc 1.100.1` / `cargo 1.100.1`，默认 host `x86_64-pc-windows-msvc`，已安装 VS 2022 Build Tools（`D:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools`） |
| Oracle 客户端 | 本机未安装 Instant Client；因此选型优先纯 Rust 驱动，避免部署时依赖 Oracle Client DLL |
| 参考实现 | PostgREST（Haskell）源码在本机，用于逐项对齐语法、状态码、错误码与响应头 |

`Cargo.toml` 当前依赖已可离线编译，`cargo build` / `cargo test`（167 个单测 + 18 + 16 个集成测试，
`--features oracle` 时 177 个单测）在两种配置下均通过，`orest.exe` 可启动并返回 PostgREST 形状的响应；
M1 已接上 `oracledb` 连接池与 schema cache 加载。

## 2. 技术栈选型

| 层次 | 选型 | 说明 |
| --- | --- | --- |
| Web 框架 | `axum 0.8` + `hyper 1` + `tower` / `tower-http 0.7`（CORS、Trace） | 与 PostgREST 一致的「路径即资源」路由；`/{table}`、`/rpc/{name}`、`/` |
| 异步运行时 | `tokio 1`（multi-thread） | DB 驱动是阻塞 API，所有数据库工作放进 `spawn_blocking`，每个请求一个阻塞任务（= PostgREST 的 transaction-per-request） |
| Oracle 驱动 | **`oracledb 26.0.0-beta.7`**（Oracle 官方，纯 Rust，无需 Oracle Client） | 支持连接池、REF CURSOR、JSON/LOB/VECTOR、DML RETURNING、批量绑定、语句缓存、调用超时、`current_schema` 连接属性、代理连接；客户端字符集固定 UTF-8 |
| 驱动备选 | `oracle 0.6.3`（OCI/ODPI-C） | 需要 Instant Client + C 编译器；仅当必须使用 OCI 专有特性（如某些 AQ/通知）时再引入 |
| JWT | `jsonwebtoken 12` + `rust_crypto` 特性 | 纯 Rust 加密后端，Windows 上不需要 CMake/NASM（`aws_lc_rs` 需要）；HS256 已实现，RS/ES + JWKS 在 M3 补 |
| 序列化 | `serde` / `serde_json`（`preserve_order`） | 列顺序与 JSON 输出顺序一致，贴近 PostgREST |
| 其它 | `clap 4`、`tracing` + `tracing-subscriber`、`percent-encoding`、`async-trait`、`thiserror` | CLI、结构化日志、URL 解码、错误类型 |

Windows 构建要求（已在本机验证）：

* MSVC 目标（默认）；`rustup` 已把 VS Build Tools 的链接器纳入搜索路径，直接 `cargo build` 即可。
* `oracledb` 不依赖 C 工具链、不依赖 Instant Client，产物是单个 `orest.exe`。
* 若改用 OCI 驱动：需安装 Instant Client 23 + 设置 `PATH`/`OCI_LIB_DIR`，并且构建期需要 `cl.exe`。

## 3. PostgREST 行为 → Oracle 映射

### 3.1 路由

| PostgREST | oREST | 说明 |
| --- | --- | --- |
| `GET /` | 同 | OpenAPI 文档（`application/openapi+json`）；**与其它端点一样先鉴权**（匿名访问关闭时无 token → PGRST302/401）；`openapi-mode=disabled` 时返回 PGRST126/404 |
| `GET/HEAD /{table}` | 同 | 读资源，表/视图/同义词 |
| `POST/PATCH/PUT/DELETE /{table}` | 同 | 写入（M3） |
| `GET/POST /rpc/{fn}` | 同，且支持 `pkg.fn` | Oracle 包内例程挂在 `/{package}.{function}` 路径上 |
| 其它路径 | 同 | PGRST125 / 404 |

### 3.2 查询语法（已实现解析，`src/query/`）

* **select**：`*`、`col`、`alias:col`、`col::cast`、`col.sum()/avg()/count()/max()/min()`、`count()`、
  JSON 路径 `col->key`、`col->>key`、`col->0`、`col->>-1`、嵌入 `rel(...)`、`alias:rel(...)`、
  `rel!hint(...)`、`rel!inner/!left(...)`、`...rel(...)`（spread）。
* **过滤运算符**（与 PostgREST 完全同名，含 `not.` 前缀与 `(any)/(all)` 量词）：

  | 组 | 运算符 | Oracle 落地 |
  | --- | --- | --- |
  | 比较 | `eq gt gte lt lte neq` | `= > >= < <= <>`，字符串绑定 `:n` |
  | 模式 | `like ilike` | `LIKE` / `LOWER() LIKE LOWER()`，`*` 自动转 `%`（PostgREST 语义） |
  | 正则 | `match imatch` | `REGEXP_LIKE(col, :n)` / `REGEXP_LIKE(col, :n, 'i')` |
  | 集合 | `in.(a,b,"c,d")` | `IN (:1,:2,...)`；空集合编译为 `1 = 0`；超过 1000 个值按 `OR` 分块（`ORA-01795` 是 Oracle 的 `IN` 上限） |
  | 空值 | `is.null/not_null/true/false/unknown` | `IS [NOT] NULL`；`true/false` → `= 1` / `= 0`（Oracle 23ai 前无布尔字面量） |
  | 空安全比较 | `isdistinct` | 展开为 `!=` + 双侧 `IS NULL` 的显式布尔式（Oracle 无 `IS DISTINCT FROM`） |
  | 全文 | `fts plfts phfts wfts`（可带语言） | `CONTAINS(col, :n) > 0`（Oracle Text，需要索引） |
  | 数组/范围 | `cs cd ov sl sr nxr nxl adj` | 先解析后拒绝（PGRST127），M4 用 JSON 数组 + `JSON_EXISTS` 实现 |
* **JSON 路径**：`col->key`、`col->>key`、`col->0`、`col->-1`（负数下标换算成 `[last()]`/`[last()-(n-1)]`）
  在 `select`、过滤、`order`、逻辑树里都生效：`select`/`JSON_OBJECT` 按最后一个运算符选 `JSON_VALUE`（取文本）
  或 `JSON_QUERY`（取嵌套文档）；**过滤与排序一律用 `JSON_VALUE` 取文本**，因为 `JSON_QUERY` 返回的 `CLOB`
  在 Oracle 里既不能比较也不能排序。

* **逻辑树**：`?and=(...)`、`?or=(...)`、`?not.and=(...)`、`?rel.and=(...)`，叶子为 `field.op.value`，
  支持引号值（`name.eq."a,b"`）。
* **order**：`col`、`col.asc/desc`、`col.nullsfirst/nullslast`、多列、关系列 `rel(col).desc`、JSON 路径
  `order=col->>key`（按文本排序）。嵌入资源的 `order` 渲染在它自己的子查询里，使用的是子查询别名（`e1`），
  不是父表的 `t`。
* **分页**：`limit` / `offset` 参数与 `Range: 0-9` / `Range: items=0-9` 头，二者取交集；`limit=0` 走
  `1 = 0`（因 Oracle 不接受 `FETCH NEXT 0 ROWS`）；`db-max-rows` 对读路径（含嵌入节点）收紧 `limit`。
* **其它参数**：`on_conflict`、`access_token`（不作为过滤器）；`columns=` 只被解析、**当前不生效**。


### 3.3 输出与计数

* 每行由数据库产出 **一行一个 JSON 对象**（`JSON_OBJECT(... RETURNING CLOB)`），Rust 侧拼成数组，流式、
  不需要大缓冲；`nulls=stripped` 走 `ABSENT ON NULL`。
* `Prefer: count=exact` 用同一条语句的 `COUNT(*) OVER () AS "pgrst_total"`。
  `count=planned/estimated` 在 Oracle 没有等价物，回落到 exact（文档中记为偏差）。
* `Accept: application/vnd.pgrst.object+json` → 单对象；0 行或多行返回 **PGRST116 / 406**。
* `Content-Range` 在**每个**读响应里都出现（与上游 `Response.hs` 一致）：`0-9/100`（有 `count`）、
  `0-9/*`（无 `count`）、`*/0`、`*/3`（空页）。
* 状态码按上游 `rangeStatusHeader`：只有拿到计数（`Prefer: count`）时才能判定 —— `offset > 总数` → **416**
  （PGRST103，`offset == 总数` 是合法的空页）；返回行数 `<` 总数 → **206 Partial Content**；否则 **200**。
  未请求计数时一律 200（总数未知）。416 的响应不带 `Content-Range`（上游会带上，这是已知的细微偏差）。


### 3.4 媒体类型与协商（`src/api/media_type.rs`）

`application/json`、`text/csv`、`text/plain`、`application/octet-stream`、`application/geo+json`、
`application/openapi+json`、`application/vnd.pgrst.object+json[;nulls=stripped]`、
`application/vnd.pgrst.array+json[;nulls=stripped]`（无 `nulls=stripped` 时退化为 `application/json`）、
`application/vnd.pgrst.plan+json|text;for="..."`、`*/*`、`q=` 权重。协商时**媒体类型参数会被保留**
（只有 `q=` 被剥离），因此 `;nulls=stripped` 一定能传到查询生成那一层；两种 vendored 类型（`object+json` 的
strip 变体、`array+json;nulls=stripped`）按上游的「media handler」语义直接接受，不需要出现在可产出列表里。
CSV/二进制/plan 输出在 M2/M4 落地，当前对未知可产出类型返回 **PGRST107 / 406**（与上游一致）。

### 3.5 Prefer（`src/api/preferences.rs`）

`resolution=merge-duplicates|ignore-duplicates`、`return=representation|minimal|headers-only`、
`count=exact|planned|estimated`、`tx=commit|rollback`、`missing=default|null`、
`handling=strict|lenient`、`timezone=`、`max-affected=`。多条头合并、首次出现优先、
`handling=strict` 下未知偏好报 **PGRST122**、`timezone` 超过 24 字符报 **PGRST129**；
`Preference-Applied` 按上游顺序输出。

### 3.6 鉴权与角色

* Token 来源：`Authorization: Bearer <jwt>` 或 `?access_token=`（`GET /` 也接受后者）。
* 错误码与消息逐条对齐上游：PGRST300（服务端缺 JWT secret）、PGRST301（token 解析失败）、
  PGRST302（匿名访问关闭）、PGRST303（claims 非法，如过期/受众不符），并带
  `WWW-Authenticate: Bearer error="invalid_token"`。
* 无 token → 使用 `db-anon-role`；有 token 但无 `role` claim → 同样回落到 anon（上游行为）。
* 角色生效方式：连接池以 authenticator 身份连接，请求内 `DBMS_SESSION.SET_ROLE(:role)`，
  请求结束 `SET_ROLE('NONE')` + 清上下文 + 复位 schema 后归还连接（见 4.5）。
* 复位失败、回滚失败或请求内 panic 时**连接不归还池**（fail-close，见 4.5），槽位用尽时整代池被替换。
* claims 通过 `DBMS_SESSION.SET_CONTEXT('OREST', ...)` 暴露给数据库，等价于上游的
  `request.jwt.claims` GUC。

### 3.7 Schema 暴露

`db-schemas`（逗号分隔，第一个为默认）；`Accept-Profile` / `Content-Profile` 选择 schema；
非暴露 schema → **PGRST106 / 406** 并给出 hint（已实现）。Oracle 中 schema = 用户/owner，
`ALTER SESSION SET CURRENT_SCHEMA` 对齐上游的 `search_path`。

### 3.8 OpenAPI

`GET /` 输出 OpenAPI 3.1：每个表/视图/例程一个 path（当前为最小可用版本，M4 补 columns/参数/响应 schema），
支持 `openapi-mode=follow-privileges|ignore-privileges|disabled`。

### 3.9 错误格式与状态码

响应体固定 `{code, message, details, hint}`（`details`/`hint` 无值为 `null`），`Content-Type:
application/json; charset=utf-8`，并带 `Proxy-Status: orest; error=<code>`（上游为 `PostgREST; ...`，
这是唯一有意的标识差异）。

已实现/已映射的错误码：

| 码 | HTTP | 触发 |
| --- | --- | --- |
| PGRST100 | 400 | 查询参数解析失败（`failed to parse filter/select/order/...`） |
| PGRST102 | 400 | 请求体非法（含 upsert 批次列集不一致、`POST {}` 时表无列） |
| PGRST103 | 416 | Range 不可满足 |
| PGRST106 | 406 | schema 未暴露 |
| PGRST107 | 406 | 无可用媒体类型 |
| PGRST108 | 400 | 过滤/排序引用了未被嵌入的资源 |
| PGRST116 | 406 | 单对象强制失败 |
| PGRST117 | 405 | 不支持的方法 |
| PGRST122 | 400 | `handling=strict` 下非法 Prefer |
| PGRST123 | 400 | 禁用聚合 |
| PGRST125 | 404 | 路径非法 |
| PGRST126 | 404 | OpenAPI 关闭 |
| PGRST127 | 400 | 尚未实现/无法映射的特性 |
| PGRST129 | 400 | `timezone` 过长 |
| PGRST200/201 | 400/300 | 无关系 / 关系不唯一 |
| PGRST202 | 404 | 例程不存在 |
| PGRST204/205 | 400/404 | 列 / 表不存在 |
| PGRST300-303 | 500/401/401/401 | JWT |
| PGRST002 | 503 | schema cache 不可用（未加载完成 / 数据库不可达） |
| PGRST003 | 503 | 拿不到连接（池已关闭、建连失败，或 `db-pool-acquisition-timeout` 内没有空闲槽位；换池后会自愈） |
| PGRSTX00 | 500 | 没有 Oracle 错误号的驱动错误（协议/传输/内部 panic），不属于客户端问题 |

**已定义但未接线的错误**：`PGRST101`（RPC 方法不允许，目前统一走 `PGRST117`）、`PGRST105`
（过滤条件与主键不匹配，`PUT` 未实现所以暂时用不到）。两者在 `src/error.rs` 里保留，等对应功能上线再接。


数据库错误：`code` 使用 Oracle 错误号（如 `ORA-00001`），HTTP 状态按下表映射（对齐上游 SQLSTATE 规则）：

| Oracle | HTTP | 对应上游 SQLSTATE |
| --- | --- | --- |
| `ORA-00001` | 409 | 23505 unique_violation |
| `ORA-02291 / 02292` | 409 | 23503 foreign_key_violation |
| `ORA-00942` | 404 | 42P01 undefined_table |
| `ORA-01031` | 403 | 42501 insufficient_privilege |
| `ORA-16000` | 405 | 25006 read_only |
| `ORA-03113/03114/12541/12514/01034` | 503 | 08xxx connection |
| `ORA-01722/01843/06502/12899` | 400 | 22xxx data exception |
| 其它 | 400 | 默认（上游 `_ -> 400`） |

驱动错误里**没有** `ORA-xxxxx` 的（传输中断、协议错误、worker panic）走 `PGRSTX00` / **500**，不再当作 400，
避免把服务端故障报成客户端错误。

## 4. Oracle 差异与设计决策

### 4.1 标识符大小写与引号

Oracle 未加引号的标识符被折叠为大写，加了引号的按原样存储。策略：

* schema cache 保存数据字典里的**原始拼写**（`ALL_TAB_COLUMNS.COLUMN_NAME` 等）。
* URL 查找先精确匹配，再大小写不敏感匹配（`TODOS` ← `/todos`）。
* 生成的 SQL **一律加引号并转义**（`"API"."TODOS"`），对大小写混合对象同样安全。
* JSON 输出的键使用数据字典拼写。`db-identifier-case=lower` 目前**只被解析和保存、不改变任何行为**
  （输出仍是原始拼写）；要真正小写输出需要同时改 JSON 键与 URL/参数解析，属于后续工作。


### 4.2 数据类型映射

| Oracle | JSON | 说明 |
| --- | --- | --- |
| `NUMBER`(scale≠0)、`BINARY_FLOAT/DOUBLE`、`FLOAT` | number | 由 Oracle JSON 生成器格式化，保精度 |
| `NUMBER`(scale=0)、`INTEGER` | number（整数） | 同上 |
| `DATE` | ISO-8601 字符串 | Oracle 的 `DATE` 含时分秒 |
| `TIMESTAMP [WITH TIME ZONE]` | ISO-8601 字符串 | |
| `VARCHAR2/CHAR/CLOB/NCLOB` | string | `text/plain` 时输出原文 |
| `BLOB/RAW` | 十六进制/`\x` 字符串；`application/octet-stream` 时输出二进制 | M2 |
| `BOOLEAN`（23ai）、`NUMBER(1)`、`CHAR(1)` | true/false | `is.true/false` 走 `= 1/0`；字面量支持在 23ai 打开 |
| `JSON`（21c+） | 内联 JSON | 用 `JSON_QUERY` 包裹避免被转义成字符串 |
| `VECTOR`（23ai） | 数字数组 | M4 |

所有值都以 **`VARCHAR2` 绑定**（`BindValue::Text`），日期/时间戳交给 Oracle 按会话的
`NLS_DATE_FORMAT` / `NLS_TIMESTAMP_FORMAT` / `NLS_TIMESTAMP_TZ_FORMAT` 以及
`NLS_NUMERIC_CHARACTERS`（固定为 `.,`，JSON 小数点在 locale 下才能解析）隐式转换。服务器默认 locale
是 `DD-MON-RR`，会让 `?created_at=gt.2024-01-02T03:04:05` 直接报 `ORA-01861`，因此每个请求开始时把这些项
固定成 ISO-8601（见 4.5）。`BindValue::Bool` 绑定为 `NUMBER(1)` 的 1/0（23ai 前的 Oracle 拒绝 BOOLEAN 绑定）。

### 4.3 JSON 生成：放在数据库侧，按行输出

PostgREST 让 PostgreSQL 生成 JSON（`json_agg(row_to_json(...))`）。Oracle 对应做法：

```sql
SELECT JSON_OBJECT('ID' VALUE t."ID", 'NAME' VALUE t."NAME" RETURNING CLOB) AS "pgrst_json",
       COUNT(*) OVER () AS "pgrst_total"
  FROM "API"."TODOS" t
 WHERE t."ID" = :1
 ORDER BY t."ID" DESC NULLS FIRST
 OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY
```

选择「一行一个 JSON 对象、由 Rust 拼数组」而不是 `JSON_ARRAYAGG` 的原因：

1. `JSON_ARRAYAGG` 的 `ORDER BY` 在 19c 不可用，聚合内排序不可靠；
2. 逐行流式读取，内存占用与页大小成正比，不受聚合结果集大小限制；
3. 类型格式化（日期 ISO-8601、`NUMBER` 精度）交给 Oracle，避免在 Rust 侧重写一整套类型映射；
4. 输出顺序 = `ORDER BY` 顺序 + `OFFSET/FETCH`，分页语义与上游一致。

嵌入资源（M2）在同一 `JSON_OBJECT` 中用相关子查询实现，并用 `JSON_QUERY(...)` 防止 JSON 文本被当作字符串：

```sql
'actors' VALUE JSON_QUERY((SELECT JSON_ARRAYAGG(...) FROM ...), '$')
```

Oracle 12c 起支持 `OUTER APPLY`/`LATERAL`，与上游的 `LEFT JOIN LATERAL` 语义一致；`!inner` 对应
`CROSS APPLY` + `IS NOT NULL` 过滤。

**M2 实际落地的形状**（`src/plan/read.rs` + `src/sql/read.rs`）：

* many-to-one / one-to-one（`select=projects(name)`）→ 标量子查询，`ROWNUM = 1` 保证单行：

  ```sql
  'projects' VALUE JSON_QUERY((SELECT JSON_OBJECT('NAME' VALUE e1."NAME" RETURNING CLOB) AS "pgrst_json"
                                 FROM "API"."PROJECTS" e1
                                WHERE e1."ID" = t."PROJECT_ID" AND ROWNUM = 1), '$')
  ```

* one-to-many（`select=todos(id)`）→ `JSON_ARRAYAGG` 套在**内联视图**上，内联视图里带 `ORDER BY`/
  `OFFSET ... FETCH`，因此嵌入资源的排序与分页仍然可用（19c 的聚合内 `ORDER BY` 不可用，所以排序
  只写在内联视图里）；空集合用 `NVL(..., TO_CLOB('[]'))` 归一为 `[]`：

  ```sql
  'todos' VALUE JSON_QUERY(NVL((SELECT JSON_ARRAYAGG(a2."pgrst_json" RETURNING CLOB)
                                  FROM (SELECT JSON_OBJECT(...) AS "pgrst_json"
                                          FROM "API"."TODOS" e1
                                         WHERE e1."PROJECT_ID" = t."ID"
                                         ORDER BY e1."ID" DESC) a2), TO_CLOB('[]')), '$')
  ```

* `!inner` → 父查询追加 `EXISTS (SELECT 1 FROM <子表> <别名> WHERE <连接条件> AND <子过滤>)`；
* `...projects(name)`（spread）→ 父查询 `LEFT JOIN`，子列以 join 别名（`sp1`、`sp2`…）渲染进同一个
  JSON 对象；spread 上不支持 `order`/`limit`（PGRST127）；
* 嵌入路径上的 `?rel.col=eq.x`、`?rel.order=`、`?rel.limit=` 会在子查询里生效；指向未嵌入资源的
  参数按上游规则报 PGRST108；
* 聚合（`count()/sum()/avg()/min()/max()`）→ 表达式直接进 `JSON_OBJECT`，非聚合列进 `GROUP BY`；
  纯聚合（没有非聚合列）时不加 `GROUP BY` 且忽略 `ORDER BY`（否则 Oracle 报列未分组）；
  `count()` 映射到 `COUNT(*)`，`Prefer: count=exact` 的 `COUNT(*) OVER ()` 在分组后统计分组数。

### 4.4 关系与嵌入的元数据

上游用 `pg_constraint` 推导 FK 图。Oracle 对应查询已写入 `src/schema/catalog.rs`：

* `ALL_TABLES` + `ALL_VIEWS` + `ALL_MVIEWS` → 可访问资源（排除回收站 `BIN$%`）
* `ALL_TAB_COLUMNS` → 列、类型、精度、可空性
* `ALL_CONSTRAINTS`/`ALL_CONS_COLUMNS`（`P`/`U`/`R`）→ 主键、唯一键、外键；复合外键**两侧列按约束里的
  `POSITION` 一一配对**（各自排序再 zip 会把列配错），只有和唯一键集合做比较时才排序
* `ALL_ARGUMENTS`/`ALL_PROCEDURES` → 例程签名（含包内例程、重载）

**尚未实现**：公共同义词（`ALL_SYNONYMS`）。当前 schema cache 只包含 `db-schemas` 里的表/视图/物化视图，
同义词既不解析也不展开，`db-extra-search-path` 也还没有落地。


关系方向与基数按上游规则推导：FK 列集等于源表主键/唯一键 → one-to-one，否则 many-to-one；反向为
one-to-many。`!hint` 优先匹配约束名，其次目标表名；歧义时 **PGRST201 / 300** 并在 `details` 里列出候选。

### 4.5 角色切换与连接池

上游：单池 + 每请求 `SET LOCAL ROLE`。Oracle 对应：

* `SET ROLE` 是 SQL\*Plus 命令而不是 SQL 语句，因此角色切换走
  `DBMS_SESSION.SET_ROLE(:1)`（参数是绑定字符串），关闭时为 `DBMS_SESSION.SET_ROLE('NONE')`。
* 只有**直接授予**连接用户的角色才能被启用；角色通常应排除在 `DEFAULT ROLE` 之外。
* 会话级状态（角色、`CURRENT_SCHEMA`、`SYS_CONTEXT`）会跨请求残留，因此归还连接前必须
  禁用角色 + 清上下文 + 复位 `CURRENT_SCHEMA`（`src/db/session.rs` 给出语句与校验，
  `OracleDatabase::with_session` 在请求结束/失败后统一执行）。
* **fail-close 的归还策略**：只有「请求体正常结束 + （失败时）回滚成功 + 复位成功」三者都成立，
  连接才回池。复位失败、回滚失败，或请求处理过程中 panic（`catch_unwind`）时，连接会被**丢弃**：
  `oracledb` 26.0.0-beta.7 没有「销毁池中连接」的公开 API（`Connection::close()` 和 `Drop` 都只是把连接
  还给池），所以被丢弃的连接连同它的槽位许可一起留在当前这一代池的「废弃物」列表里，绝不服务下一个请求。
  客户端看到的仍是原始错误。
* **池的可恢复性（不会因为丢弃而单调缩小）**：`OracleDatabase` 里保存的是**一代**连接池
  （`PoolGeneration` = 池本体 + 每槽位一个 `Semaphore` 许可 + 废弃物列表）。每次请求先取一个许可
  （`db-pool-acquisition-timeout` 超时即 PGRST003），再取连接；被丢弃的会话占住许可不放，于是信号量
  准确反映「池还剩多少可用槽位」。当**所有槽位都被丢弃的会话占住**，或整代池到达
  `db-pool-max-lifetime` / 空闲超过 `db-pool-max-idletime` 时，`with_session` 在开始处换一代池：
  新建池 → 在写锁下整体替换 → 旧一代被释放（先把废弃物里的会话还给旧池，再随旧池一起关闭），
  因此 PGRST003 只是暂时状态，不需要重启进程。
  换池时正在执行的老请求不受影响：连接到手后就不再碰池，也不再持锁。
* **与 PostgREST 的四项池配置对齐**：`db-pool`（最大连接数，默认 10）、
  `db-pool-acquisition-timeout`（等连接的秒数，默认 10，旧名 `db-pool-timeout` 也接受）、
  `db-pool-max-lifetime`（默认 1800 秒）、`db-pool-max-idletime`（默认 30 秒），后两项为 `0` 表示关闭回收。
  驱动只提供最小/最大连接数与 ping 间隔，因此寿命与空闲是按**整代池**回收的，且在请求开始时惰性判断
  （下一次请求先换池再干活），不是后台逐连接回收 —— 对「换库/故障切换后不使用旧连接」的目标等价。
* **NLS**：每个请求开始、执行任何业务语句之前，把 `NLS_DATE_FORMAT` / `NLS_TIMESTAMP_FORMAT` /
  `NLS_TIMESTAMP_TZ_FORMAT` 设为 ISO-8601（`YYYY-MM-DD"T"HH24:MI:SS` 等），否则文本绑定到 `DATE`/
  `TIMESTAMP` 列会按服务器 locale 解析而报 `ORA-01861`。放在请求开始时执行，是为了让
  `ALTER SESSION` 可能的隐式提交落在请求事务之外（见「待真库验证」）。
* 需要更强隔离时（每个角色独立数据库账号）：改用**代理连接**（`ALTER USER app GRANT CONNECT THROUGH
  authenticator`），代价是 `oracledb` 连接池只支持同构池，需要按角色建多个池。

* 角色名无法绑定，因此只能接受 `[A-Za-z0-9_$#]` 标识符，否则 401/PGRST301，杜绝注入。

### 4.6 RLS / pre-request

* 上游用 `set_config('request.jwt.claims', ...)` + RLS 策略。Oracle 对应：
  `DBMS_SESSION.SET_CONTEXT('OREST', 'request.jwt.claims', :1)`（值用绑定，键值不拼字符串），
  再配合 `DBMS_RLS.ADD_POLICY` + `SYS_CONTEXT('OREST', 'request.jwt.claims')`。
  部署脚本需先 `CREATE CONTEXT OREST USING ...`。
* 因为 `SET_CONTEXT` 在未创建命名空间时会报 ORA-01031，该行为由 `db-jwt-context`
  （默认 `false`）开关控制；打开前必须先创建 `OREST` 上下文命名空间。
* `pre-request`（`[db.<名称>]` 组）→ 每请求在事务开头、主语句之前执行一次 PL/SQL 过程
  （渲染为 `BEGIN "S"."P"; END;`；表读写、RPC、`/_QUERIES` 四条路径都执行）。
  配置加载时校验过程名，写法 `API.PRE_REQUEST` 或 `PRE_REQUEST`。

### 4.7 RPC

* 上游 `/rpc/fn` 映射到 `SETOF` 函数。Oracle 侧：
  * 返回 `SYS_REFCURSOR` 的函数 / 带 `OUT SYS_REFCURSOR` 的过程 → 结果集（驱动原生支持 `DB_TYPE_CURSOR`）；
  * 标量/记录返回 → 单行 JSON；
  * 包内例程路径为 `/rpc/{package}.{function}`；
  * 参数从 JSON body / query 按名称绑定；`POST` + `Content-Type: text/plain|application/octet-stream` 对应
    单个未命名参数（上游语义）。
* 重载解析与 `PGRST202/203` 对齐上游：按参数名集合选候选，多于一个报歧义。

**M2 实际落地的形状**（`src/sql/rpc.rs` + `server.rs::rpc`）：

* 参数从 query（排除 `select/order/limit/offset/columns/on_conflict/and/or/access_token` 这些查询语法键）
  与 JSON body 合并，body 优先；非 JSON body 绑定到唯一入参。参数按例程签名位置**位置绑定**
  （`ALL_ARGUMENTS` 的顺序），中间缺参按 PGRST202 报错；
* 标量/日期/文本返回 → `SELECT JSON_OBJECT('v' VALUE "S"."F"(:1) RETURNING CLOB) ... FROM DUAL`，
  Rust 侧解析该文档并取出 `v` 作为响应体（数字是数字、字符串带引号），因此不需要 OUT 绑定；
* 返回类型含 `JSON` → 直接把函数返回值当 JSON 文档（`SELECT "S"."F"(:1) AS "pgrst_json" FROM DUAL`）；
* 过程 → `BEGIN "S"."PKG"."P"(:1); END;`，响应 204；
* `Prefer: return=minimal` → 204；
* **未支持**（PGRST127）：`SYS_REFCURSOR` 结果集、`OUT`/`IN OUT` 参数。原因是当前驱动没有可用的
  OUT 绑定/cursor 取数路径，先明确降级而不是给出不确定行为。

### 4.8 写路径：ROWID 方案（`src/plan/write.rs` + `src/sql/write.rs`）

上游每次写都是单条 `WITH ... INSERT/UPDATE/DELETE ... RETURNING ... SELECT json_agg(...)`。Oracle 没有
DML-in-CTE，也没有 `RETURNING <json>`，驱动同样不支持 `RETURNING ... INTO`/OUT 绑定，因此 orest 在**
同一个事务、同一个会话**内用多条语句实现等价语义：

| 请求 | 语句顺序 |
| --- | --- |
| `POST` 单行 | `INSERT INTO ... VALUES (...)` → （需要表示时）`SELECT JSON_OBJECT ... WHERE <主键> IN (...)` |
| `POST {}`（无任何列） | Oracle 没有 `INSERT INTO t () VALUES ()` / `DEFAULT VALUES`，改为列出**全部列**并逐列写 `DEFAULT`：`INSERT INTO t (c1, c2) VALUES (DEFAULT, DEFAULT)`，列默认值仍由数据库产生 |
| `POST` 多行 | `INSERT ALL INTO ... VALUES (...) INTO ... SELECT 1 FROM DUAL`（每行可带自己的列清单，因此 `missing=default` 仍走列默认值） |
| `POST` + `resolution` | `MERGE INTO t USING (SELECT ... FROM DUAL [UNION ALL ...]) s ON (<on_conflict 或主键>) WHEN MATCHED THEN UPDATE SET ... WHEN NOT MATCHED THEN INSERT ...`；`ignore-duplicates` 省略 `WHEN MATCHED` |
| `PATCH` | `SELECT ROWIDTOCHAR(t.ROWID) ... WHERE <过滤>` → `UPDATE ... SET ... WHERE ROWID IN (...)` → （需要表示时）按同一批 ROWID 读回 JSON |
| `DELETE` | `SELECT ROWIDTOCHAR(...)` → （需要表示时）先读回 JSON → `DELETE ... WHERE ROWID IN (...)` |

要点与偏离：

* 先取 ROWID 再按 ROWID 写入，保证“过滤命中的行”只被求值一次，避免读写之间行变化导致的影响行数
  与返回行不一致；`limit/offset` 作用在 ROWID 选择那一步。
* `POST` 的返回行只能通过**请求体里出现的主键值**回读；主键由序列/`IDENTITY` 生成时无法回读
  （Oracle 无 `RETURNING JSON`、驱动无 OUT 绑定），此时仍返回 201，但 `return=representation` 的
  数组为空、`Location` 省略。这是与上游最明显的偏离，等 M3 用 `RETURNING ROWID INTO` 的驱动能力或
  `JSON_TABLE` 批插补齐。
* `Prefer: max-affected` 在提交前检查影响行数，超出时回滚并返回 PGRST124（仅在 `handling=strict` 时
  生效，与上游一致）；`Prefer: tx=rollback` 回滚而不提交；`Preference-Applied` 回显已生效的偏好。
* upsert（`MERGE`）只有**一份列清单**，因此 `missing=default` 下批次内各行的列集必须一致，否则
  PGRST102（用 `missing=null` 可以补齐缺列）；SQL 层还会二次校验，避免把缺列静默填成 `NULL`。
* 状态码：`POST` → 201（`Location: /{库名}/{table}?pk=eq.<值>`，取第一行可定位的主键）；`PATCH`/`DELETE` →
  200（`return=representation`）或 204；`PUT` → PGRST117。
* `Content-Range` 在写响应里**总是**出现（上游 `Response.hs`）：`POST`/`DELETE` 是 `*/<影响行数>`
  （未请求计数时 `*/*`），`PATCH` 是 `0-(n-1)/<影响行数>`（未请求计数时 `0-(n-1)/*`，`n=0` 时左半段为 `*`）。
* `nulls=stripped` 对读、`POST` 的返回表示、`PATCH` 的返回表示都生效（`ABSENT ON NULL`）。


### 4.9 明确降级或暂不支持的项

| 特性 | 处理 |
| --- | --- |
| 数组/范围运算 `cs cd ov sl sr nxr nxl adj`、`any/all` | PGRST127；M4 用 JSON 数组 + `JSON_EXISTS` |
| 全文检索语法差异 | 映射到 `CONTAINS()`（需要 Oracle Text 索引）；语言参数暂不支持 |
| `count=planned/estimated` | 回落 exact |
| `application/vnd.pgrst.plan+*` | PGRST107 |
| CSV / 二进制输出 | M2 未做，仍 PGRST107 |
| RPC 的 `SYS_REFCURSOR` 结果集、`OUT`/`IN OUT` 参数 | PGRST127（驱动无 OUT 绑定/cursor 取数路径） |
| `POST` 返回序列/`IDENTITY` 生成的主键 | 只能按请求体里的主键回读；缺失时 201 且表示为空（见 4.8） |
| spread（`...rel(*)`）的 `order`/`limit`、spread 内的嵌套嵌入 | PGRST127 |
| `Prefer: missing=default` 在 upsert 中 | 要求同一批行使用相同列集，否则 PGRST102 |
| 事务型 DDL 触发的 schema cache 重载 | 用 `DBMS_UTILITY`/`USER_OBJECTS` 轮询 + `OREST` 内部 `NOTIFY` 等价物（M4） |

### 4.10 待真库验证（本机无 Oracle，未凭猜测改动）

下面四处实现按 Oracle 文档语义编写，但本机没有可用实例，结论待第 8 节的 spike 在真库上复跑确认；
在验证之前不要把它们当作已确认行为：

| 项 | 当前实现 | 需要确认的问题 |
| --- | --- | --- |
| `INSERT ALL` 的影响行数 | 多行 `POST` 直接取驱动的 `rows_affected()` | 驱动/服务端是否返回「插入的行数」而不是 `1`；若是 `1`，多行 `POST` 的 `Content-Range: */N` 与 `Prefer: count` 需要改成按返回行数计算 |
| `DBMS_SESSION.SET_ROLE('NONE')` | 会话复位用它禁用角色 | 对**属于 `DEFAULT ROLE` 的角色**，`SET_ROLE('NONE')` 会回落到默认角色而不是「无角色」；若如此，需要显式禁用每个默认角色或让连接用户没有默认角色 |
| `ALTER SESSION SET NLS_*` | 每个请求开始时设置三项 ISO 格式，且放在请求第一条业务语句之前 | 该语句是否隐式提交当前事务；放在请求开始处执行，即便提交也落在请求事务之外，但 NLS 是否会被后续 `SET ROLE` 等语句重置仍需确认 |
| `INSERT ... VALUES (DEFAULT, ...)` | `POST {}` 与批插用 `DEFAULT` 关键字列出表的所有列 | `DEFAULT` 关键字在 `VALUES`/`INSERT ALL` 里的可用性与生成列（虚拟列）行为；若虚拟列被算进列清单会报 ORA-54013 |
| 换池时旧池的关闭 | 旧一代池被替换时先清空废弃物列表（会话归还旧池），再由 `Pool::drop → close()` 关闭整代池 | `Pool::close()` 在有 busy 连接时会失败（此时后续归还仍会释放）。需在真库上确认反复换池后 `v$session` 的连接数不增长 |

## 5. 工程骨架（当前状态）

```
Cargo.toml            # axum/tokio/oracledb(可选)/jsonwebtoken(rust_crypto)/...
rust-toolchain.toml
src/
├── main.rs           # CLI + 启动 + 优雅退出
├── lib.rs
├── config.rs         # PGRST_*/OREST_* 环境变量 + 配置文件（已验证）
├── error.rs          # PGRST 错误码、状态映射、ORA→HTTP（已验证）
├── openapi.rs        # 由 SchemaCache 生成 OpenAPI 3.1（paths/schemas/parameters）
├── api/
│   ├── media_type.rs # 媒体类型 + Accept 协商（已验证）
│   ├── preferences.rs# Prefer 解析 / Preference-Applied（已验证）
│   └── range.rs      # limit/offset/Range/Content-Range（已验证）
├── auth/jwt.rs       # HS256 校验、role claim、PGRST300-303（已验证）
├── query/            # select/filter/order/逻辑树解析（已验证）
├── plan/
│   ├── read.rs       # 请求 → ReadPlan（列/过滤/排序/范围/计数/嵌入/聚合）
│   └── write.rs      # 请求 → WritePlan（POST/PATCH/DELETE/upsert）
├── sql/
│   ├── ident.rs      # 标识符引号化
│   ├── read.rs       # 读 SQL（JSON_OBJECT 逐行 + 相关子查询嵌入 + 聚合 + ROWID 读取）
│   ├── write.rs      # INSERT / INSERT ALL / MERGE / UPDATE|DELETE ... WHERE ROWID IN
│   └── rpc.rs        # 例程调用（SELECT ... FROM DUAL / BEGIN ... END）
├── schema/           # SchemaCache 类型、数据字典查询（JSON 行）、加载器 load.rs
├── db/               # Database/DbSession trait、会话语句、oracledb 集成（feature=oracle）
│   └── oracle.rs     # 连接池 + spawn_blocking + 动态绑定 + CLOB 取数 + 会话复位
├── bin/spike.rs      # 对真库的驱动验收脚本（required-features = ["oracle"]）
└── server.rs         # axum 路由：读/写/RPC/OpenAPI 端到端接线（PGRST002/503 兜底）

tests/read_path.rs    # 假数据库跑通 GET：路由 → plan → SQL → 响应（含嵌入/聚合/OpenAPI）
tests/write_path.rs   # 假数据库跑通写/RPC：语句序列、状态码、Location、会话角色/claims
```

已完成并验证（M1）：`cargo build` / `cargo test`（默认 106 个单测，`--features oracle` 107 个；
另有 4 个集成测试）在两种配置下均通过；`cargo clippy` 无 error（`result_large_err`、
`collapsible_if` 等告警为 M0 既有项，本次未改动相关代码）；`GET /{table}` 的计划、SQL（含绑定）与响应形状
由集成测试断言；数据库不可达（`--features oracle` 且连接串指向空闲端口）时 `/` 与 `/{table}`
均返回 PGRST002/503；无 `oracle` feature 时用空缓存提供 OpenAPI 与 PGRST205，便于离线调试。

已完成并验证（M2，全部离线）：读路径补齐嵌入（many-to-one / one-to-many / `!inner` / `!hint` /
spread）与聚合；写路径（`POST`/`PATCH`/`DELETE` + upsert，`Prefer: return|resolution|missing|tx|
max-affected`，`Location`/`Content-Range`/`Preference-Applied`）；`GET|POST /rpc/{name}`；由
SchemaCache 生成的 OpenAPI 3.1；JWT 的 role/claims 在读、写、RPC 三条路径上都落到
`DBMS_SESSION.SET_ROLE`/`SET_CONTEXT` 与 `ALTER SESSION SET CURRENT_SCHEMA`（`db-jwt-context` 控制
`SET_CONTEXT`）。`cargo test` 默认 167 个单测 + 18 + 16 个集成测试；`cargo test --features oracle`
177 + 18 + 16，两种配置全绿，`cargo clippy --all-targets` 无 error（`result_large_err` 等 M0 既有告警仍在）。
本机没有 Docker（`docker` 命令不存在），
因此没有起 Oracle Free 容器，真库相关结论仍待第 8 节的 spike 复跑和 4.10 的待验证项。

已完成并验证（M2 修复批次，全部离线）：复位失败/回滚失败/panic 时连接不归还池（fail-close），
槽位占满/到达寿命/空闲超限时整代连接池被替换（PGRST003 不再需要重启才能恢复），池参数与 PostgREST 的
`db-pool`/`db-pool-acquisition-timeout`/`db-pool-max-lifetime`/`db-pool-max-idletime` 对齐；
`GET /` 与其它端点一样鉴权；嵌入资源的 `order` 使用子查询别名；过滤/排序/逻辑树保留 JSON 路径且一律取文本；
复合外键两侧列按 `POSITION` 配对；`neq` 落 `<>`；会话 NLS 固定为 ISO-8601；`IN` 列表与 `ROWID IN` 超过
1000 项自动分块；upsert 批次列集不一致报 PGRST102；`POST {}` 用 `DEFAULT` 列默认值插入；`Content-Range`/
206/416 按上游规则；`nulls=stripped` 穿透协商到 SQL；`db-max-rows` 收紧读路径分页。

尚未接线：CSV/二进制输出、RPC 的 REF CURSOR/OUT 参数、schema cache 自动重载
（M3-M4）。驱动行为中依赖真库的结论见第 8 节。

## 6. 里程碑

**M0 骨架（已完成）**：工程可编译、可启动、错误/配置/解析/读 SQL 生成齐备，并有单测覆盖。

**M1 驱动与 schema cache（已完成）**
* 完成 `oracledb` 集成：连接池、`spawn_blocking` 包装、动态绑定、CLOB→String、错误码提取；
* 用 `schema/catalog.rs` 的查询加载表/列/键/例程并构建缓存；
* 验收：`GET /todos` 返回真实数据；`?select=id&order=id.desc&limit=2` 与 PostgREST 输出逐字节一致（列名/顺序/类型）；
* 健康检查：数据库不可达时返回 PGRST002/503。

**M2 读路径完整 + 写路径/RPC/OpenAPI（离线部分已完成）**
* 嵌入（`JSON_QUERY` 相关子查询 + `JSON_ARRAYAGG` 内联视图）、`!inner/!left`、`!hint`、spread；
* `count()/sum()/avg()/min()/max()` 聚合（`GROUP BY`）；
* 写路径（ROWID 方案 + `INSERT ALL` + `MERGE`）、RPC、OpenAPI；
* 遗留：CSV/二进制输出、`::cast` 的边角语义、与上游 `test/spec` 的逐条对齐（`nulls=stripped` 与 JSON 路径
  在 select/过滤/排序/逻辑树上的语义已在 M2 修复批次里补齐）。

**M3 写入与 RPC 的强一致补齐**
* `UPDATE/DELETE ... RETURNING ... BULK COLLECT INTO` 或驱动的 OUT 绑定，让 `POST` 能返回由序列/
  `IDENTITY` 生成的主键；RPC 的 REF CURSOR / OUT 参数；
* 验收：状态码/`Location`/`Content-Range`/`Preference-Applied` 与上游一致。

**M4 安全、可观测与部署**
* RLS 部署脚本（`CREATE CONTEXT` + `DBMS_RLS` 示例）、代理连接模式、JWKS/RS256；
* 结构化日志（Apache 风格/JSON）、`Server-Timing`、指标端点；
* schema cache 自动重载、Windows 服务化包装与安装脚本。

## 7. Windows 构建与部署

```powershell
cargo build --release            # 产物: target\release\orest.exe
.\target\release\orest.exe .\config\orest.toml
```

* 配置来源：配置文件（TOML 格式）+ 环境变量，后者覆盖前者。
  变量名与 PostgREST 相同（`PGRST_DB_URI`、`PGRST_DB_SCHEMAS`、`PGRST_DB_ANON_ROLE`、
  `PGRST_JWT_SECRET`、`PGRST_DB_POOL`、`PGRST_DB_MAX_ROWS`、`PGRST_SERVER_HOST/PORT` 等），
  Oracle 专有项用 `OREST_*`（如 `OREST_DB_IDENTIFIER_CASE`、`OREST_DB_JWT_CONTEXT`）。
  示例见 `config/orest.toml.example`。
* 连接串：`oracle://user:password@host:1521/service`（EZConnect）或 TNS 别名；密码支持百分号转义。
* 服务化：用 `sc.exe create orest binPath= "...\orest.exe ...\orest.toml" start= auto`，
  或 WinSW/NSSM；服务账户需具备配置文件读权限与日志目录写权限。
* 无 Oracle Client 依赖：不需要 `oci.dll`，也不需要 `TNS_ADMIN`（用 EZConnect 或显式
  `set_config_dir` 指向 `tnsnames.ora` 目录）。
* 网络：防火墙放通 `server-port`；数据库侧建议 TLS（驱动支持单向/双向 TLS）。
* 发布：`orest.exe` + `config\orest.toml` 两个文件即可；版本号通过 `orest --version` 获取，
  升级前备份配置，进程内 schema cache 会在启动时重建。

## 8. 驱动 spike 结论（M1）

spike 分两部分：可离线验证的结论落在 `src/db/oracle.rs`（生产代码）与 `tests/read_path.rs`
（端到端），只能对真库验证的项由 `src/bin/spike.rs` 输出 PASS/FAIL/UNKNOWN。本机没有可连的 Oracle
（1521 无监听、无 Instant Client），因此下表的“依据”明确区分了两类证据。

| 问题 | 结论 | 依据 |
| --- | --- | --- |
| 动态绑定 API | `Conn::query/execute(&str, &[&dyn ToDbValue])`；`PreparedBinds` 持有值并借出 trait object；`NULL` 用 `Option<String>::None`（VARCHAR2 空值，由 Oracle 隐式转换）；`BindValue::Number` 能装进 `i64` 时绑 `NUMBER`，否则保留文本以不丢精度 | 编译期由 `impl ToDbValue for Option<T>` 保证；单测 `db::oracle::tests::binds_are_typed_and_alive` |
| CLOB→String | 默认（不调用 `fetch_lobs()`）CLOB/NCLOB 直接取为 `String`，`row.get::<String>(0)` 可用；`json_value` 仍保留 `Lob` + `read_to_end` 兜底 | 官方文档 `doc/lob.md` §9.1；兜底分支可编译 |
| `JSON_OBJECT ... RETURNING CLOB` 长度 | `RETURNING CLOB` 规避 VARCHAR2 的 4000/32767 字节上限（否则 ORA-40478），文档大小只受 LOB 存储限制；逐行输出使内存与页大小成正比 | `spike` 的 `clob json` 检查生成 100×4000 字节文档并解析 JSON、核对键数（需真库） |
| `SET ROLE` | `SET ROLE` 是 SQL\*Plus 命令，不是 SQL；必须用 `DBMS_SESSION.SET_ROLE`（参数为绑定字符串）。角色需直接授予连接用户，建议排除在 `DEFAULT ROLE` 外；会话结束前 `SET_ROLE('NONE')` 复位 | `src/db/session.rs` 单测；`spike` 的 `role switch` 读取 `SESSION_ROLES`/`CURRENT_USER` 复核（需真库） |
| PDB 中的角色切换 | 角色是会话级状态，连接落在哪个 PDB 只影响可见的角色/对象；spike 先打印 `SYS_CONTEXT('USERENV','CON_NAME')`，再在同一个连接上切换角色，因此结论与 PDB/CDB 无关，只与“角色是否授予了该连接用户”有关 | `spike` 的 `session`/`role switch` 输出（需真库） |
| JSON 生成性能 | 未测得真实数字（无库）；spike 对 80 kB 文档跑 20 次给出 min/avg/max，用于判断是否需要按页大小调 `db-pool`/`db-max-rows` | `spike` 的 `json timing`（需真库） |
| `SET_CONTEXT` 前提 | 未创建 `OREST` 上下文命名空间时 `DBMS_SESSION.SET_CONTEXT` 报 ORA-01031，因此用 `db-jwt-context`（默认 false）控制；spike 的 `session context` 检查会报告该前置条件 | `spike` 的 `session context`（需真库） |
| 每角色一个连接池 | 暂不需要：单池 + 每请求 `SET_ROLE` 已与上游语义等价；代理连接留到 M4 做更强隔离 | 设计决策，见 4.5 |
| `CONTAINS()` 全文检索 | 需要 Oracle Text 索引，缺索引时报 ORA-20000/DRG-10599；M2 落地时在错误提示中说明 | 待 M2 |
| 无法复位时销毁连接 | `oracledb` 26.0.0-beta.7 没有「销毁池中连接」的 API：`Connection::close()` 与 `Drop` 都只是归还池（只有传输层已坏时才由池自己丢弃）。因此复位/回滚失败或请求内 panic 时把连接留在当前一代池的废弃物列表里（连同槽位许可），槽位占满或到达寿命/空闲上限时整代池被替换，旧池关闭时这些物理连接一并释放 | `src/db/oracle.rs` 单测：注入复位/回滚失败与 panic 的 `run_guarded`、`pool_is_stale`、`pool_config`；换池本身需真库 |
| `NLS_*_FORMAT` | 每请求开始时把日期/时间戳格式固定为 ISO-8601，文本绑定才能正确隐式转换；`ALTER SESSION` 是否隐式提交仍待真库确认（放在请求第一条业务语句之前，提交也落在请求事务之外） | `src/db/session.rs::nls_formats` 单测（语句形状）；真库结论见 4.10 |

对真库复跑（输出 `PASS/FAIL/UNKNOWN`，退出码非 0 表示有失败项）：

```powershell
$env:OREST_SPIKE_URI = "oracle://api:secret@dbhost:1521/orclpdb"
$env:OREST_SPIKE_ROLE = "anon"   # 可选：验证 DBMS_SESSION.SET_ROLE
cargo run --features oracle --bin spike
```

未跑真库时的等价验证方式：

* `cargo test --features oracle`：驱动类型检查 + 绑定/会话语句单测 + 假数据库端到端读路径；
* `OREST_SPIKE_URI` 未设置时 spike 直接以退出码 2 结束，明确表示“未验证”，不会伪报 PASS；
* `--features oracle` 且连接串指向空闲端口启动 `orest`，`GET /` 与 `GET /todos` 均返回
  PGRST002/503，验证不可达时的降级行为。
