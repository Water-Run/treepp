# `tree++`：更现代的 Windows `tree` 命令

*[English](./README.md)*

`tree++` 仅支持 Windows。它保留系统 `tree.com` 熟悉的 CMD 参数和文本布局，
并增加过滤、元数据、深度限制、并行批处理扫描以及机器可读输出。

1.0.0 的主要能力：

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
`treepp-v1.0.0-windows-x64.zip`，解压后将 `treepp.exe` 所在目录加入
`PATH`。

在 Windows Terminal 中执行：

```powershell
treepp /V
```

预期输出：

```text
treepp 1.0.0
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

冻结后的 1.0.0 候选版本与 0.5.0 在 13 个确定性 Windows 夹具上执行
字节级等价的可见工作。每个版本和场景先预热 2 次，再按固定 ABBA/BAAB
顺序采样 20 次，共接受 520 条样本。耗时取中位数，内存取最近秩 p95
峰值工作集；负数表示更快。

测试主机：Windows NT 10.0.26220.0、Intel Core i7-14650HX、39.8 GiB
内存、NTFS、Rust 1.95.0，并开启 Microsoft Defender 实时保护。

<!-- treepp-performance-table:start -->
| 场景 | 0.5.0 中位数 (ms) | 1.0.0 中位数 (ms) | 耗时变化 | 0.5.0 p95 (MiB) | 1.0.0 p95 (MiB) | 门禁 |
|---|---:|---:|---:|---:|---:|---|
| `streaming_core` | 47.378 | 47.393 | +0.0% | 4.54 | 4.68 | pass |
| `batch_t1` | 66.424 | 48.610 | -26.8% | 6.46 | 6.74 | pass |
| `batch_t2` | 49.563 | 38.416 | -22.5% | 6.70 | 6.91 | pass |
| `batch_t4` | 41.477 | 36.331 | -12.4% | 6.79 | 6.86 | pass |
| `batch_t8` | 37.975 | 29.962 | -21.1% | 7.06 | 7.79 | pass |
| `batch_t16` | 39.435 | 29.970 | -24.0% | 7.87 | 9.47 | pass |
| `batch_t32` | 24.175 | 23.348 | -3.4% | 8.25 | 12.11 | pass |
| `disk_usage` | 23.739 | 24.829 | +4.6% | 7.36 | 8.55 | observation |
| `deep_disk_usage_level` | 98.332 | 67.141 | -31.7% | 17.46 | 6.40 | pass |
| `gitignore_dense` | 81.413 | 38.701 | -52.5% | 7.05 | 7.36 | pass |
| `wide` | 274.411 | 277.115 | +1.0% | 7.70 | 10.64 | observation |
| `deep` | 25.204 | 26.537 | +5.3% | 4.34 | 4.23 | observation |
| `many_small_files` | 32.832 | 38.440 | +17.1% | 15.27 | 24.43 | observation |
<!-- treepp-performance-table:end -->

核心流式和批处理场景允许的中位数回退上限为 5%；
`deep_disk_usage_level` 要求中位耗时至少下降 15%、p95 内存至少下降 20%，
且隐藏节点构造数必须为 0；`gitignore_dense` 要求中位耗时至少下降 10%。
标为 `observation` 的行不设发布阈值，也不作为性能承诺。

这些数字只代表已记录机器上的固定夹具，不是对所有硬件的概括。完整样本、
工作等价摘要、扫描不变量、ConPTY 观测、环境、二进制哈希、门禁结论和
复现命令均已提交到
[1.0.0 性能证据](./docs/superpowers/evidence/1.0.0-performance/README.md)。

## 结构化输出

JSON、YAML、TOML 必须与批处理模式一起使用：

```powershell
treepp /B /F --format json
treepp /B /F --format yaml --output tree.yaml
treepp /B /F --format toml --output -
```

结构化 stdout 永远只包含文档本身；扫描警告和文件写入成功通知写到 stderr。
`--output -` 明确选择 stdout。`/SI` 只允许与真实文件目标组合。

1.0.0 的 `treepp.pretty.v2` 是破坏性 schema 更新：

- 根和任意深度的子项都使用同一个递归 node 模型；
- 文件 metadata 不再因所在深度或格式而丢失；
- 可选字段直接省略，不写 `null`；
- 大小保持整数，时间使用 RFC 3339；
- `/L` 同时约束序列化节点和 `/RP` 的可见统计；
- `complete` 在发生任何可恢复扫描错误后为 `false`，即使
  `--errors ignore` 隐藏了诊断记录。

完整语义、限制和退出码请参阅
[tree++ 参数说明](./OPTIONS-zh.md)。
