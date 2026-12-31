//! Platform identity and host metrics for the stage1 stream server.

pub mod default_mic;
// 运行时动态库自检（`--ops deps`）。Linux 上是 ELF 的 DT_NEEDED + loader 搜索
// 路径；Windows 上这段逻辑不参与（依赖随包内 DLL 分发），但模块本身是纯 std，
// 不需要按平台切开。
pub mod deps;
pub mod host;
// 双平台切开（M1）：Windows 实现原样保留在 hwenc_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "hwenc_win.rs"]
pub mod hwenc;
#[cfg(not(windows))]
#[path = "hwenc_linux.rs"]
pub mod hwenc;
pub mod sysinfo;
// 双平台切开（M1）：Windows 实现原样保留在 taskbar_win.rs，Linux 走同签名空实现。
// Windows 源码零改动——这是「行为不变」最硬的保证。
#[cfg(windows)]
#[path = "taskbar_win.rs"]
pub mod taskbar;
#[cfg(not(windows))]
#[path = "taskbar_linux.rs"]
pub mod taskbar;
pub mod virtual_mic;
// Linux 显示服务器（Xvfb）的能力检查与预备。Windows 分支没有对应物：那边
// "显示模式"是操作系统原生能力（`ChangeDisplaySettingsEx`），Linux 要靠一个
// 带补丁的 X server 才有同样的能力，所以"装/起之前先查环境"这件事必须自己做。
#[cfg(not(windows))]
pub mod xvfb;

pub use host::node_name;
pub use sysinfo::{HostSample, Sampler};

/// 机器档位（#5）：ERP 绑定时据此写入开箱默认视频档位。
///
/// - `"vm"`：只有虚拟显卡（VMware/VirtualBox/QXL/微软基本显示）或看不到任何适配器；
///   软件 VP8 + 30fps，避免在虚拟显示上开 VP9 60fps 把 CPU 吃满。
/// - `"gpu"`：看到了非虚拟显示适配器（实体机或 GPU 云主机）；给 60fps + VP9 档位。
///
/// 只用于绑定时的默认值，管理员之后在 ERP 里保存的 profile 永远覆盖它。
pub fn machine_class() -> &'static str {
    let report = hwenc::probe();
    if report.adapters.is_empty() {
        return "vm";
    }
    if report.adapters.iter().all(|a| is_virtual_adapter_name(&a.name)) {
        "vm"
    } else {
        "gpu"
    }
}

/// 适配器名是否属于常见的虚拟显示驱动（比较宽松：名字里带这些关键字就算虚拟）。
pub fn is_virtual_adapter_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "vmware",
        "virtualbox",
        "virtual",
        "qxl",
        "hyper-v",
        "basic display",
        "basic render",
        "cirrus",
        "bochs",
        "red hat",
        "parsec",
        "spacedesk",
        "idd",
    ]
    .iter()
    .any(|kw| n.contains(kw))
}

#[cfg(test)]
mod machine_class_tests {
    use super::is_virtual_adapter_name;

    #[test]
    fn virtual_adapters_are_recognised() {
        assert!(is_virtual_adapter_name("VMware SVGA 3D"));
        assert!(is_virtual_adapter_name("Microsoft Basic Display Adapter"));
        assert!(is_virtual_adapter_name("Red Hat QXL controller"));
        assert!(is_virtual_adapter_name("VirtualBox Graphics Adapter"));
    }

    #[test]
    fn real_adapters_are_not_virtual() {
        assert!(!is_virtual_adapter_name("NVIDIA GeForce RTX 3060"));
        assert!(!is_virtual_adapter_name("AMD Radeon RX 6800"));
        assert!(!is_virtual_adapter_name("Intel(R) UHD Graphics 630"));
    }
}
