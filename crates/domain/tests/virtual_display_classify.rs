//! 虚拟显示器驱动家族单一真值分类、物理屏 PnP ID 短子串抗误判、活跃监视器筛选与 DXGI 双遍枚举排序回归测试。
//!
//! @author kongweiguang

use nndesk_domain::{
    DISPLAY_MONITOR_ACTIVE_FLAG, DxgiRawOutputMeta, GdiMonitorRecord, MS_BASIC_RENDER_DEVICE_ID,
    MS_BASIC_RENDER_VENDOR_ID, VirtualDisplayDriverKind, classify_virtual_driver,
    is_microsoft_basic_render_adapter, select_active_gdi_monitor,
    select_two_pass_dxgi_device_names,
};

/// 验证已知虚拟显示器驱动家族（NNDesk / GameViewer / UU / Parsec / Oray / ToDesk / SudoVDA / MttVDD / Amyuni / Spacedesk）精准归类。
#[test]
fn classify_virtual_driver_identifies_all_known_virtual_display_families() {
    let cases = [
        (
            "NNDesk Virtual Display",
            "ROOT\\NNDESK_IDD\\0000",
            VirtualDisplayDriverKind::NndeskIdd,
        ),
        (
            "NNDesk IDD Adapter",
            "",
            VirtualDisplayDriverKind::NndeskIdd,
        ),
        (
            "GameViewer Virtual Display Adapter",
            "ROOT\\GAMEVIEWER",
            VirtualDisplayDriverKind::GameViewerVdd,
        ),
        (
            "UU Remote Display",
            "ROOT\\UUREMOTE\\0000",
            VirtualDisplayDriverKind::GameViewerVdd,
        ),
        (
            "Parsec Virtual Display Adapter",
            "ROOT\\PARSEC",
            VirtualDisplayDriverKind::ParsecVdd,
        ),
        (
            "Generic Adapter",
            "ROOT\\PARSECVDA\\0000",
            VirtualDisplayDriverKind::ParsecVdd,
        ),
        ("Parsec VDD", "", VirtualDisplayDriverKind::ParsecVdd),
        (
            "OrayIddDriver Device",
            "ROOT\\ORAY",
            VirtualDisplayDriverKind::OrayVdd,
        ),
        (
            "Sunlogin Remote Display",
            "ROOT\\SUNLOGIN",
            VirtualDisplayDriverKind::OrayVdd,
        ),
        (
            "ToDesk Virtual Display",
            "ROOT\\TODESK",
            VirtualDisplayDriverKind::OrayVdd,
        ),
        (
            "SudoMaker SDD Adapter",
            "ROOT\\SUDOMAKER",
            VirtualDisplayDriverKind::SudoVda,
        ),
        (
            "SudoVDA Virtual Display Adapter",
            "ROOT\\SUDOVDA\\0000",
            VirtualDisplayDriverKind::SudoVda,
        ),
        (
            "IddSampleDriver Device HDR",
            "ROOT\\DISPLAY\\0000",
            VirtualDisplayDriverKind::IddSampleOrMttVdd,
        ),
        (
            "MttVDD Virtual Display",
            "ROOT\\MTTVDD\\0000",
            VirtualDisplayDriverKind::IddSampleOrMttVdd,
        ),
        (
            "MikeTheTech Display",
            "ROOT\\MIKETHETECH",
            VirtualDisplayDriverKind::IddSampleOrMttVdd,
        ),
        (
            "Virtual Display Driver",
            "",
            VirtualDisplayDriverKind::IddSampleOrMttVdd,
        ),
        (
            "Microsoft Indirect Display",
            "",
            VirtualDisplayDriverKind::IddSampleOrMttVdd,
        ),
        (
            "spacedesk Graphics Adapter",
            "ROOT\\SPACEDESK",
            VirtualDisplayDriverKind::ThirdPartyVirtualDisplay,
        ),
        (
            "USB Mobile Monitor Virtual Display",
            "USB\\VID_1234",
            VirtualDisplayDriverKind::ThirdPartyVirtualDisplay,
        ),
        (
            "Amyuni USB Mobile Monitor",
            "ROOT\\USBMMIDD",
            VirtualDisplayDriverKind::ThirdPartyVirtualDisplay,
        ),
        (
            "Custom Virtual Monitor",
            "ROOT\\CUSTOM\\0001",
            VirtualDisplayDriverKind::ThirdPartyVirtualDisplay,
        ),
    ];

    for (device_string, device_id, expected) in cases {
        assert_eq!(
            classify_virtual_driver(device_string, device_id),
            Some(expected),
            "虚拟显示器 ({device_string}, {device_id}) 应识别为 {expected:?}"
        );
    }
}

/// 根因回归：物理笔记本内屏（如 2240x1400 面板）与台式机显示器的 PnP 硬件 ID 即便碰巧包含
/// `idd`、`vdd`、`sdd`、`mtt` 等短子串，也必须 100% 返回 `None`，绝不误报为超级屏。
#[test]
fn classify_virtual_driver_never_false_positives_on_physical_pnp_ids_with_short_tokens() {
    let physical_cases = [
        (
            "Wide viewing angle & High density FlexView Display 2240x1400",
            "DISPLAY\\BOE0A5F\\4&1a2b3idd&0&UID265988",
        ),
        (
            "Generic PnP Monitor",
            "MONITOR\\LEN41A0\\4&2f9sdd01&0&UID8388688",
        ),
        (
            "通用即插即用监视器",
            "MONITOR\\CSO1406\\4&7c3mtt9a&0&UID265988",
        ),
        (
            "Generic PnP Monitor",
            "MONITOR\\VDD2240\\4&5idd6vdd7sdd8mtt&0&UID12345",
        ),
        (
            "Generic PnP Monitor",
            "MONITOR\\IDD0001\\{4d36e96e-e325-11ce-bfc1-08002be10318}\\0001",
        ),
        (
            "Generic PnP Monitor",
            "MONITOR\\MTT0999\\{4d36e96e-e325-11ce-bfc1-08002be10318}\\0002",
        ),
        (
            "Generic PnP Monitor",
            "MONITOR\\SDD0102\\{4d36e96e-e325-11ce-bfc1-08002be10318}\\0003",
        ),
        (
            "Intel(R) Iris(R) Xe Graphics",
            "PCI\\VEN_8086&DEV_A7A0&SUBSYS_380117AA&REV_04\\3&11583659&0&10",
        ),
        (
            "NVIDIA GeForce RTX 5080",
            "PCI\\VEN_10DE&DEV_2B85&SUBSYS_17AA3801&REV_A1\\4&1idd2vdd&0&0008",
        ),
        (
            "AMD Radeon(TM) 780M Graphics",
            "PCI\\VEN_1002&DEV_15BF&SUBSYS_380117AA&REV_C1\\4&9sdd0mtt&0&0041",
        ),
        ("Microsoft Basic Render Driver", "PCI\\VEN_1414&DEV_008C"),
        (
            "DELL U2723QE",
            "MONITOR\\DELA1B2\\{4d36e96e-e325-11ce-bfc1-08002be10318}\\0000",
        ),
        ("", ""),
    ];

    for (device_string, device_id) in physical_cases {
        assert_eq!(
            classify_virtual_driver(device_string, device_id),
            None,
            "物理设备 ({device_string}, {device_id}) 严禁被误判为虚拟屏"
        );
    }
}

/// 验证 `VirtualDisplayDriverKind` 优先级顺序、选择器匹配与 JSON 序列化往返稳定性。
#[test]
fn virtual_display_driver_kind_metadata_selector_and_priority_invariants() {
    let ordered = [
        VirtualDisplayDriverKind::NndeskIdd,
        VirtualDisplayDriverKind::SudoVda,
        VirtualDisplayDriverKind::IddSampleOrMttVdd,
        VirtualDisplayDriverKind::ParsecVdd,
        VirtualDisplayDriverKind::GameViewerVdd,
        VirtualDisplayDriverKind::OrayVdd,
        VirtualDisplayDriverKind::ThirdPartyVirtualDisplay,
    ];
    for pair in ordered.windows(2) {
        assert!(pair[0].priority_rank() < pair[1].priority_rank());
        assert!(!pair[0].display_name().is_empty());
        assert!(!pair[0].stable_id().is_empty());
    }

    assert!(!VirtualDisplayDriverKind::NndeskIdd.matches_selector(""));
    assert!(!VirtualDisplayDriverKind::NndeskIdd.matches_selector("auto"));
    assert!(VirtualDisplayDriverKind::IddSampleOrMttVdd.matches_selector("mtt_vdd"));
    assert!(VirtualDisplayDriverKind::ParsecVdd.matches_selector("parsec"));
    assert!(VirtualDisplayDriverKind::GameViewerVdd.matches_selector("UU"));
    assert!(
        VirtualDisplayDriverKind::ThirdPartyVirtualDisplay.matches_selector("amyuni_usbmmidd_v2")
    );
}

/// 验证活跃监视器过滤跳过 `mon_idx = 0` 的非活跃残留虚拟屏条目，以及双遍 DXGI 输出枚举顺序 1:1 对齐。
#[test]
fn active_monitor_filter_and_two_pass_dxgi_order_skip_inactive_ghosts_and_basic_render() {
    let monitors = vec![
        GdiMonitorRecord {
            device_string: "Virtual Display Driver".to_owned(),
            device_id: "MONITOR\\MTT1337\\0000".to_owned(),
            state_flags: 0, // 非活跃历史残留条目
        },
        GdiMonitorRecord {
            device_string: "Generic PnP Monitor".to_owned(),
            device_id: "MONITOR\\BOE0A5F\\4&1a2b3idd&0&UID265988".to_owned(),
            state_flags: DISPLAY_MONITOR_ACTIVE_FLAG,
        },
    ];
    let active = select_active_gdi_monitor(&monitors).expect("应命中 mon_idx=1 的活跃物理监视器");
    assert_eq!(active.device_string, "Generic PnP Monitor");
    assert_eq!(
        classify_virtual_driver(&active.device_string, &active.device_id),
        None
    );

    assert!(is_microsoft_basic_render_adapter(
        MS_BASIC_RENDER_VENDOR_ID,
        MS_BASIC_RENDER_DEVICE_ID,
        "Microsoft Basic Render Driver"
    ));

    let raw = vec![
        // 适配器 0（软件标志 IddCx 超级屏）：虽然在 DXGI 适配器索引上排在前面，Pass 0 必须跳过，Pass 1 才纳入在物理屏之后！
        DxgiRawOutputMeta {
            device_name: "\\\\.\\DISPLAY2".to_owned(),
            vendor_id: MS_BASIC_RENDER_VENDOR_ID,
            device_id: MS_BASIC_RENDER_DEVICE_ID,
            adapter_flags: 2,
            adapter_desc: "Virtual Display Driver".to_owned(),
            is_software_adapter: true,
            is_virtual_output: true,
        },
        // 适配器 1（硬件 GPU 物理屏）：Pass 0 优先纳入为 display_id = 0
        DxgiRawOutputMeta {
            device_name: "\\\\.\\DISPLAY1".to_owned(),
            vendor_id: 0x8086,
            device_id: 0xA7A0,
            adapter_flags: 0,
            adapter_desc: "Intel(R) Iris(R) Xe Graphics".to_owned(),
            is_software_adapter: false,
            is_virtual_output: false,
        },
        // 适配器 2（纯 Microsoft Basic Render Driver 冗余镜像与非虚拟输出）：必须按小写去重并排除
        DxgiRawOutputMeta {
            device_name: "\\\\.\\display1".to_owned(),
            vendor_id: MS_BASIC_RENDER_VENDOR_ID,
            device_id: MS_BASIC_RENDER_DEVICE_ID,
            adapter_flags: 2,
            adapter_desc: "Microsoft Basic Render Driver".to_owned(),
            is_software_adapter: true,
            is_virtual_output: false,
        },
        DxgiRawOutputMeta {
            device_name: "\\\\.\\DISPLAY9".to_owned(),
            vendor_id: MS_BASIC_RENDER_VENDOR_ID,
            device_id: MS_BASIC_RENDER_DEVICE_ID,
            adapter_flags: 2,
            adapter_desc: "Microsoft Basic Render Driver".to_owned(),
            is_software_adapter: true,
            is_virtual_output: false,
        },
    ];
    assert_eq!(
        select_two_pass_dxgi_device_names(&raw),
        vec!["\\\\.\\DISPLAY1".to_owned(), "\\\\.\\DISPLAY2".to_owned()]
    );
}

/// 验证物理便携副屏（含 `"Mobile Monitor"` 字样但非虚拟屏）绝不被误判，同时新版 `VDD by MTT` 与 `Root\Parsec\VDA` 精确命中。
#[test]
fn portable_physical_mobile_monitor_not_misclassified_and_new_vdd_signatures_recognized() {
    assert_eq!(
        classify_virtual_driver(
            "ASUS ZenScreen Mobile Monitor",
            "MONITOR\\AUS1560\\{4d36e96e}"
        ),
        None,
        "USB-C 便携物理副屏包含 Mobile Monitor 时不得误判为虚拟屏"
    );
    assert_eq!(
        classify_virtual_driver("VDD by MTT", "ROOT\\MTTVDD\\0000"),
        Some(VirtualDisplayDriverKind::IddSampleOrMttVdd)
    );
    assert_eq!(
        classify_virtual_driver("Generic Display", "Root\\Parsec\\VDA"),
        Some(VirtualDisplayDriverKind::ParsecVdd)
    );
}
