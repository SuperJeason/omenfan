# omenfan

用 Rust + [GPUI](https://gpui.rs) 编写的惠普游戏本（OMEN / Victus）风扇控制小工具：独立窗口、单文件便携运行，需要管理员权限。

![screenshot](docs/screenshot.png)

## 功能

| 操作 | 行为 |
| --- | --- |
| **自动曲线** | 按 ACPI 热区最高温度查曲线下发档位：45 °C→20%，55→25，65→35，75→50，85→70，95→90，100→100，中间线性插值 |
| **手动档** | 切换到「手动」页显示滑块，`0–100%`（步长 5，硬下限 5%），拖动即时生效（150 ms 合并下发）；关闭程序后保持生效 |

界面读数每秒刷新：大号数字是 EC 实际档位（`0x2D`），右侧显示当前模式与温度（ACPI 热区最高温 + `0x23` 传感器 0/1）；下方展示双/三风扇独立读数、近 36 秒趋势线和实时自动温控曲线。自动模式下不显示手动滑块，窗口自动收紧；手动模式下展开滑块（含约 63% 的 EC 低温封顶参考刻度）。

## 设置

底栏右侧「设置」打开设置弹窗：

- **自启动**：创建当前用户的计划任务（最高权限），登录 Windows 后自动以管理员身份启动，无需手动确认 UAC。
- **自动检查更新**：启动时检查 GitHub Releases 最新版本；发现新版本时底栏「设置」按钮会提示「新版本」，可在弹窗中打开下载页。
- **版本信息**：弹窗内显示当前版本与检查状态，也可随时手动检查更新。

## 原理

通过惠普 WMI BIOS 接口控制风扇：连接 `root\wmi` 命名空间下带 `hpqBIOSInt*` 方法的类（常见为 `hpqBIntM`），通过 `hpqBDataIn` 嵌对象调用 `ExecMethod`，不安装驱动、不进入内核，全部使用 `windows` crate 的 COM 接口（`IWbemLocator` / `IWbemServices` / `IWbemClassObject`）直接完成，不依赖脚本宿主或 .NET 运行时。

| 命令字 | 作用 |
| --- | --- |
| `0x2D` | 读实际档位 |
| `0x2E` | 写档位（需先用 `0x1A` 接管，EC 才会执行） |
| `0x27` | 最大风开关 |
| `0x1A{0xFF,48}` | 让 EC 把风扇控制权交给软件（均衡模式 48） |
| `0x23` | 风扇温度传感器 0/1（本机为环境/红外传感器，不是 CPU 温度） |
| `0x2C` | 读取风扇拓扑，判断是否存在第三颗风扇 |

## 权限

调用 `root\wmi` 的 HP BIOS 接口需要管理员权限（普通用户枚举实例会直接返回 `Access denied`）。

- 进程清单为 `asInvoker`；启动时自检权限，非管理员会通过 `ShellExecuteW("runas")` 重新拉起自己（弹 UAC），拿到权限后原进程退出。
- 同一程序只允许运行一个实例（命名互斥量），重复启动会把已有窗口调到前台。
- `--probe` 命令行探测不会自我提权，便于在普通终端查看错误信息。

## 便携版与退出行为

- **单文件便携**：开启 `+crt-static` 静态链接，不依赖 `VCRUNTIME140.dll`，可直接拷贝 exe 运行。
- **手动档**：关闭窗口或退出时，会落实最后一次手动设定并保留在 EC 上，关闭程序后继续生效。
- **自动曲线**：需要程序保持开启才能随温度调整；关闭程序时保留当前档位，不会强制改写。
- **配置文件**：默认把上次模式、手动档与自动检查更新开关保存在 exe 同目录的 `omenfan.ini`（目录不可写时回退 `%LOCALAPPDATA%\omenfan\omenfan.ini`），下次打开自动恢复。

## 构建

需要较新的 stable 工具链（GPUI 0.3 使用到了 1.93+ 的 API，本机实测 rustc 1.100.1）：

```bash
rustup update stable
cargo build --release
```

产物：`target\release\omenfan.exe`（约 6.6 MB，自带图标，静态链接 CRT）。运行需要 DirectX 11（GPUI 在 Windows 上的渲染后端）。

推送 `v*` 标签（或手动触发 `Build and Release Portable` 工作流）会自动在 GitHub Actions 中打包 `omenfan.exe` 与 `omenfan-windows-x64.zip` 并发布到 Releases。

## 命令行调试

```
omenfan.exe --demo                      # 演示模式：不碰 WMI，界面数据是模拟的
omenfan.exe --probe                     # 只读探测：打印接口、档位、传感器、温度
omenfan.exe --probe --auto              # 额外下发 0x27{0} + 0x1A
omenfan.exe --probe --max               # 额外下发最大风
omenfan.exe --probe --set 40            # 额外接管并设手动档 40%
omenfan.exe --probe --diag              # 逐步自检 WMI 管线
```

`--probe` 的输出可重定向到文件；普通权限运行能直接看到「没有管理员权限」这条路径。

## 内存占用

GPUI 是 GPU 加速框架（DirectX 11 swapchain + DirectWrite 字形图集），空闲开窗时实测：

| 口径 | 数值 |
| --- | --- |
| 任务管理器默认「内存」（活跃私有工作集，`WorkingSetPrivate`） | ~46 MB |
| 工作集 `WorkingSet64`（含共享 DLL/驱动页） | ~86 MB |
| 提交大小 `PrivateMemorySize64` | ~75 MB |

界面本身很轻：没有图片资源、没有 WebView，只有一个引擎线程每秒轮询一次 WMI，UI 线程 200 ms 读取一次内存快照，值没变就不重绘。

## 日志

`%LOCALAPPDATA%\omenfan\omenfan.log`：启动、接口就绪、模式切换、EC 卡住重发、错误、退出保留档位都会记录。

## 已知限制

- 手动档会被 EC 按当前温度封顶（低温约 63%）；需要突破封顶可用 `--probe --max`。
- 自动曲线由程序每秒按温度表计算下发，不是 BIOS 曲线；关闭程序后不会继续调整，需要保持程序开启。
- `0x2E{0}` 会让第二风扇停转，因此滑块和代码都把下限硬卡在 5%。
- 温度中的 `0x23` 传感器在这台机是环境/红外（约 35 °C），自动曲线使用的是 `MSAcpi_ThermalZoneTemperature` 中最高的热区温度。
