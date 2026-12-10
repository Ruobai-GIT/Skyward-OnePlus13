# Skyward-OnePlus13

[English](README.md) | 简体中文

面向一加 13（PJZ110）的 Rust Android Recovery 定制分支，基于 Skyward 构建。本仓库是 **R11 QA-HOLD 开发快照**，不是正式发布版本。

## 目标机型与状态

| 项目 | 状态 |
| --- | --- |
| 目标设备 | OnePlus 13 / PJZ110 |
| 设备配置 | `devices/dodge.toml`；内部代号 `OP5D0DL1` |
| WLAN | 已验证，但代码与文档仍标记为实验性 |
| Android Release 编译 | 改名前快照已通过既有本机编译 |
| 离线候选镜像检查 | 改名前快照已通过既有本机 QA |
| Linux 主机完整验收 | 1,340 项通过、5 项失败、1 项忽略；退出码 101 |
| 真机发布验证 | 待完成 |
| 包体/设备身份链 | 待完成；配置、ramdisk 和发布文件名需要一致 |
| AVB / OEM 信任验证 | 尚未建立；候选镜像不代表已签名 AVB 发布包 |
| 正式交付 | **HOLD** |

设备配置和 WLAN 验证结果不等同于完整镜像通过真机验收。这个 QA 快照不应视为可直接刷写的正式版本；本快照也没有发布正式固件 Release。

应用内更新地址已指向本仓库。仓库目前为私有且尚无 Release；更新客户端未携带 GitHub 凭据，因此当前检查更新会收到 GitHub 404。

## Recovery 功能

Recovery 首页保留核心恢复流程：data 解密、安装刷机包、备份与恢复、挂载、清除、双系统、槽位与重启控制、USB/MTP 文件传输和设置。普通启动先进入 data 解密流程，准备好后返回 Recovery 首页。

本分支新增或保留的界面包括：

- **Root 模块管理**：在 `/data/adb/modules` 下进行有上限的元数据扫描，支持启用/禁用和标记移除；不会运行模块脚本，也不会递归删除模块内容。
- **静态文档浏览器**：支持查看文本、打开链接和基础表单；不实现 JavaScript、完整 CSS、图片布局、下载、上传或复杂登录流程，也不会持久化保存凭据。
- **新建文件或文件夹**：在符合条件的内部存储目录创建单个新条目；采用独占创建，不覆盖已有条目，也不会递归创建父目录。
- **终端、计算器和时钟**。
- 浅色/深色主题和已有的多语言界面。

当前 Recovery 界面已经移除旧版桌面式启动器、书库、音乐播放器和游戏启动器。首页就是 Recovery 界面；旧截图或上游文档中的这些体验不代表当前版本仍然存在。

## 构建环境

仓库通过 `rust-toolchain.toml` 固定 Rust 版本，目标为 Android API 30 和 Android NDK r29。GitHub Actions 会按设备配置构建，并运行主机/Android 检查。`devices/dodge.toml` 是 PJZ110 候选配置；最终封装的 ramdisk 和产物命名仍需完成身份链对齐。

既有本机 Android Release 编译和离线候选镜像检查已经通过；完整 Linux 主机复验未通过：1,340 项测试通过、5 项失败、1 项忽略，退出码 101。另一次普通 Linux workspace build 还触发了 `unused_dependencies = deny`：`skyward-root-modules` 与 `skyward-startup` 依赖只在 Android/test 条件模块中使用。真机验收仍待完成。Android 编译或离线镜像检查不能替代主机完整验收和真机验证。

## 源码、署名与许可证

本分支保留上游署名、资源许可证和 GPL-3.0-or-later 许可证。关于导入范围和 QA 状态，见 [SOURCE_IMPORT.md](SOURCE_IMPORT.md)。About 页面署名保留为：**© 2026 Kirk Lin & 天某人 & Agr_林沐**。

[GPL-3.0-or-later](LICENSE)
