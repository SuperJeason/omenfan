# omenfan

用 Rust + [GPUI](https://gpui.rs) 写的惠普游戏本（OMEN / Victus）风扇控制小工具，独立窗口，不依赖 Win顺。

![screenshot](docs/screenshot.png)

## 功能

| 操作 | 行为 |
| --- | --- |
| **自动曲线** | 按 ACPI 热区温度查曲线下发档位（45 °C→20%，55→25，65→35，75→50，85→70，95→90，100→100，中间线性插值） |
| **手动滑块** | 仅在「手动」页显示，`0–100%`（步长 5，硬下限 5%），拖动即时生效（150 ms 合并下发）；关闭程序后手动档保持生效 |

界面读数每秒刷新：大号数字是 EC 实际档位（`0x2D`），右侧是模式与温度（ACPI 热区最高温 + `0x23` 传感器 0/1）；下方还有双/三风扇独立读数、趋势线与自动温控曲线。界面上已移除「最大转速」标签页，命令行调试仍可用 `--probe --max`。

## 原理

和 [OmenSuperHub](https://github.com/seerge/g-helper) / OmenMon 以及 Win顺插件 `super.hp-fan` 一样，走 HP WMI BIOS 接口：`root\wmi` 下带 `hpqBIOSInt*` 方法的类（这台机是 `hpqBIntM`），通过 `hpqBDataIn` 嵌对象调 `ExecMethod`，不装驱动、不进内核。

| 命令字 | 作用 |
| --- | --- |
| `0x2D` | 读实际档位 |
| `0x2E` | 写档位（`0x1A` 接管之后 EC 才听） |
| `0x27` | 最大风开关 |
| `0x1A{0xFF,48}` | 让 EC 把风扇控制权交给软件（均衡模式 48） |
| `0x23` | 风扇温度传感器 0/1（这台机是环境/红外，不是 CPU） |
| `0x2C` | 风扇拓扑，判断有没有第三颗风扇 |

WMI 调用全部用 `windows` crate 的 COM 接口（`IWbemLocator` / `IWbemServices` / `IWbemClassObject`）直接完成，没有脚本宿主、没有 .NET 运行时依赖。

## 权限

调 `root\wmi` 的 HP BIOS 接口需要管理员权限（普通用户枚举实例直接 `Access denied`）。

- 进程本身是 `asInvoker` 清单；启动时自检，不是管理员就用 `ShellExecuteW("runas")` 重新拉起自己（弹 UAC），拿到权限后原进程退出。
- 同一个程序只允许跑一个实例（命名互斥量），重复启动会把已有窗口叫到前面。
- `--probe` 命令行探测不会自我提权，方便在普通终端看错误信息。

## 便携版与退出行为

EC 一旦被软件写过档位就不会自己回 BIOS 曲线（实测 `0x27{0}`、`0x1A`、停手都不行）。

- **手动档**：退出时不再强制改写为 60%，会落实最后一次设定并保留在 EC 上，关掉程序后继续生效。
- **自动曲线**：需要程序保持开启才能随温度调整；关闭程序时保留当前档位，不会改写成 60%。
- **便携配置**：默认把上次模式和手动档保存在 exe 同目录的 `omenfan.ini`（目录不可写时回退到 `%LOCALAPPDATA%\omenfan\omenfan.ini`），下次打开会自动恢复。

## 构建

需要较新的 stable 工具链（GPUI 0.3 用到了 1.93+ 的 API，本机实测 rustc 1.100.1）：

```bash
rustup update stable
cargo build --release
```

产物：`target\release\omenfan.exe`（约 6.6 MB，自带图标）。`.cargo/config.toml` 已开启 `+crt-static`，不依赖 `VCRUNTIME140.dll`，单 exe 可直接拷贝运行；运行需要 DirectX 11（GPUI 在 Windows 上的渲染后端）。

推送 `v*` 标签（或手动触发 `Build and Release Portable` 工作流）会自动在 GitHub Actions 中打包 `omenfan.exe` 与 `omenfan-windows-x64.zip` 并发布到 Releases。

## 命令行调试

```
omenfan.exe --demo                      # 演示模式：不碰 WMI，界面数据是假的
omenfan.exe --probe                     # 只读探测：打印接口、档位、传感器、温度
omenfan.exe --probe --auto              # 额外下发 0x27{0} + 0x1A
omenfan.exe --probe --max               # 额外下发最大风
omenfan.exe --probe --set 40            # 额外接管并设手动档 40%
omenfan.exe --probe --diag              # 逐步自检 WMI 管线（哪一步失败一目了然）
```

`--probe` 的输出可重定向到文件；普通权限运行能直接看到「没有管理员权限」这条路径。

## 内存占用

GPUI 是 GPU 加速框架（DirectX 11 swapchain + DirectWrite 字形图集），空闲开窗时实测：

| 口径 | 数值 |
| --- | --- |
| 任务管理器默认「内存」（活跃私有工作集，`WorkingSetPrivate`） | ~46 MB |
| 工作集 `WorkingSet64`（含共享 DLL/驱动页） | ~86 MB |
| 提交大小 `PrivateMemorySize64` | ~75 MB |

和同为 GPUI 的 Arke 空闲 ~40 MB 是同一档（它的数字是托盘无窗口时的私有工作集）。比原生 Win32 方案（几 MB）重，但按需求用 GPUI 实现；界面本身很轻：没有图片资源、没有 WebView，只有一个引擎线程每秒轮询一次 WMI，UI 线程 200 ms 读一次内存快照，值没变就不重绘。

## 日志

`%LOCALAPPDATA%\omenfan\omenfan.log`：启动、接口就绪、模式切换、EC 卡住重发、错误、退出兜底都会记一行。

## 已知限制

- 手动档会被 EC 按当前温度封顶（低温约 63%），要拉满用「最大转速」。
- 自动模式不是 BIOS 曲线，是本程序每秒按温度表代跑；温度读不到时不会写档位。
- `0x2E{0}` 会让第二风扇停转，所以滑块和代码都把下限硬卡在 5%。
- 温度里的 `0x23` 传感器在这台机是环境/红外（约 35 °C），自动曲线吃的是 `MSAcpi_ThermalZoneTemperature` 里最高的热区。
