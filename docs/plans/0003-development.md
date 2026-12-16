# 首版开发

基线为 278ebfa。按 [总体设计](../0002-architecture.md) 和 [验收顺序](../0010-verification.md) 开发。先建立可独立验证的传输层，再接入串口和上层调用方。

## 进度与验收

- [x] A 建立三个 crate、固定工具链和锁文件、Makefile。共享协议只负责字节和状态校验，Worker 同步管道和服务异步管道分别验证固定向量、分片、EOF、越界和失序。使用已安装的 stable（1.100.1）通过 make check。
- [x] B 实现 Linux 与 Windows Worker。make check 通过协议、平台适配和独立进程 PTY 测试。W1、W2、W4 使用真实管道，W3 用临时 sysfs 和模拟 serialport 返回值。生产入口验证 Hello 和方向错误。Windows GNU 目标通过 Clippy 与构建，未运行 Windows API 或驱动测试。
- [x] B1 独立构建探针，完成连续和分片双向管道校验及 3 项异常与调用参数测试。交叉构建 Windows x64 Worker 与探针并核对导入表。无获授权的隔离主机，cmd、Windows PowerShell 5.1 和驱动实测均未运行。详见 [验证记录](../0011-worker-validation.md)。

本轮交付至 B1 探针，C～F 不在本轮范围。

## 风险与边界

管道阻塞不能阻止退出，未确认写入不能重试。默认检查使用 make check。交叉编译只证明目标构建，实机验证不在默认检查中。未经明确授权不改变主机配置、不连接设备、不启动用户服务。
