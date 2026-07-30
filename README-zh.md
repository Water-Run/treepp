# `tree++`：更现代的 Windows `tree` 命令

*[English](./README.md)*

`tree++` 仅支持 Windows。它保留系统 `tree.com` 熟悉的 CMD 参数和文本布局，
并增加过滤、元数据、深度限制、并行批处理扫描以及机器可读输出。

0.6.0 的主要能力：

- 默认使用流式文本输出；批处理模式会在内存中构造完整结果，并启用并行扫描、
  目录累计大小和结构化格式。
- JSON、YAML、TOML 共用统一的递归 `treepp.pretty.v2` schema。
- 可恢复的扫描错误采用明确的 `warn`、`strict` 或 `ignore` 策略，默认是
  `warn`。
- 文件输出先写入同目录临时文件，再以事务方式替换目标；输出文件和临时文件
  会自动从扫描结果中排除。
- 可选的原生 banner 每次运行只从
  `%SystemRoot%\System32\tree.com` 获取一次，使用当前 Windows OEM 代码页
  解码，不会创建探测文件或目录。
- 开发目录排除预设改为 `/AE` 显式启用；默认不会隐藏 `build`、
  `node_modules`、`target` 等目录。

可跨环境复现的进程级兼容矩阵覆盖 `/A` 和 `/A /F`，在普通可见文件和目录
上与 `tree.com` 比较完整文本，只允许 CRLF/LF 和易变卷序列号字段不同。
原生扩展连接符的字节受继承的控制台输出代码页影响，重定向时可能退化，因此
默认 Unicode 输出改由采用原生四列宽度的精确 UTF-8 golden 约束。大小、日期、
过滤、统计、结构化格式等扩展功能使用自己的输出契约，不属于原生
`tree.com` 兼容范围。

`tree++` 使用 Rust 实现，源码位于
[GitHub](https://github.com/Water-Run/treepp)。

## 安装

从 [Releases](https://github.com/Water-Run/treepp/releases) 下载
`treepp-v0.6.0-windows-x64.zip`，解压后将 `treepp.exe` 所在目录加入
`PATH`。

在 Windows Terminal 中执行：

```powershell
treepp /V
```

预期输出：

```text
treepp 0.6.0
```

常用调用：

```powershell
treepp /F
treepp /F /NB
treepp /B /F --format json
```

## 参数速览

| 等价参数 | 说明 |
|---|---|
| `--help` `-h` `/?` | 显示帮助 |
| `--version` `-v` `/V` | 显示版本 |
| `--files` `-f` `/F` | 显示文件 |
| `--full-path` `-p` `/FP` | 显示完整路径 |
| `--size` `-s` `/S` | 显示字节大小 |
| `--human-readable` `-H` `/HR` | 显示易读大小 |
| `--date` `-d` `/DT` | 显示修改时间 |
| `--disk-usage` `-u` `/DU` | 显示目录累计大小；需要 `/B` |
| `--ascii` `-a` `/A` | 使用原生风格 ASCII 连接线 |
| `--no-indent` `-i` `/NI` | 不显示树形连接符 |
| `--reverse` `-r` `/R` | 反转确定性排序 |
| `--level` `-L` `/L <N>` | 限制可见深度；`0` 只显示根 |
| `--include` `-m` `/M <GLOB>` | 只包含匹配文件；可重复 |
| `--exclude` `-I` `/X <GLOB>` | 排除匹配名称；可重复 |
| `--gitignore` `-g` `/G` | 遵循 `.gitignore` |
| `--auto-exclude` `/AE` | 启用开发目录排除预设 |
| `--no-auto-exclude` `/NAE` | 显式保持预设关闭 |
| `--all` `-k` `/AL` | 显示带 Windows 隐藏属性的条目 |
| `--report` `-e` `/RP` | 显示可见目录/文件数和耗时 |
| `--no-win-banner` `-N` `/NB` | 不获取原生 Windows banner |
| `--silent` `-l` `/SI` | 不写 stdout；需要真实输出文件 |
| `--output` `-o` `/O <FILE\|->` | 写文件，或用 `-` 表示 stdout |
| `--format` `/FMT <FORMAT>` | 选择 `text`、`json`、`yaml`、`toml` |
| `--errors` `-E` `/ERR <POLICY>` | 选择 `warn`、`strict`、`ignore` |
| `--batch` `-b` `/B` | 启用批处理模式 |
| `--thread` `-t` `/T <N>` | 批处理线程数；默认 `min(逻辑处理器数, 8)` |

使用 `--` 可以终止参数解析，让后续 token 始终作为路径：

```powershell
treepp -- -switch-like-directory
```

## 已验证的发布证据

0.6.0 冻结候选在 13 个确定性 Windows 夹具上与上一发布版本执行字节级等价
工作；每个版本和场景先预热 2 次，再采样 20 次，共得到 520 条计时样本。
所有发布门槛均通过：

- 流式核心场景中位耗时高 2.8%，仍在 5% 上限内；
- 所有受门槛约束的批处理线程数均在 5% 上限内，其中 T1 至 T8 快
  2.6%–25.2%；
- 深层 `/DU + /L` 快 31.8%，p95 峰值工作集低 63.5%，且深度外隐藏节点
  构造数为 0；
- `.gitignore` 密集场景快 36.5%。

这些结果只描述已记录机器上的固定夹具，不代表所有文件系统或硬件。完整输入、
观察型场景、520 条原始记录、环境、哈希和门槛判定见
[0.6.0 性能证据](./docs/superpowers/evidence/0.6.0-performance/README.md)。

## 结构化输出

JSON、YAML、TOML 必须与批处理模式一起使用：

```powershell
treepp /B /F --format json
treepp /B /F --format yaml --output tree.yaml
treepp /B /F --format toml --output -
```

结构化 stdout 永远只包含文档本身；扫描警告和文件写入成功通知写到 stderr。
`--output -` 明确选择 stdout。`/SI` 只允许与真实文件目标组合。

0.6.0 的 `treepp.pretty.v2` 是破坏性 schema 更新：

- 根和任意深度的子项都使用同一个递归 node 模型；
- 文件 metadata 不再因所在深度或格式而丢失；
- 可选字段直接省略，不写 `null`；
- 大小保持整数，时间使用 RFC 3339；
- `/L` 同时约束序列化节点和 `/RP` 的可见统计；
- `complete` 在发生任何可恢复扫描错误后为 `false`，即使
  `--errors ignore` 隐藏了诊断记录。

完整语义、限制和退出码请参阅
[tree++ 参数说明](./OPTIONS-zh.md)。
