//! 虚拟显示器生命周期策略、常驻配置校验钳位及低分辨率哑屏判定的领域单元测试。
//!
//! @author kongweiguang

use nndesk_domain::{
    DomainErrorCode, MAX_EXTEND_VIRTUAL_DISPLAYS, ResidentDisplayConfig,
    VirtualDisplayControlModel, VirtualDisplayLifetime, is_dummy_low_res_only_display,
};

#[test]
fn lifetime_and_control_model_defaults_and_trait_invariants() {
    use std::collections::HashSet;

    fn assert_serde_hash_copy<
        T: Copy + Clone + Eq + std::hash::Hash + serde::Serialize + for<'de> serde::Deserialize<'de>,
    >(
        _: T,
    ) {
    }

    assert_eq!(
        VirtualDisplayLifetime::default(),
        VirtualDisplayLifetime::SessionEphemeral
    );
    assert_eq!(
        VirtualDisplayControlModel::default(),
        VirtualDisplayControlModel::CountBasedPool
    );

    let lifetimes = [
        VirtualDisplayLifetime::Resident,
        VirtualDisplayLifetime::SessionEphemeral,
        VirtualDisplayLifetime::PrivacyOverlay,
        VirtualDisplayLifetime::External,
    ];
    let mut lifetime_set = HashSet::new();
    for item in lifetimes {
        assert_serde_hash_copy(item);
        assert!(lifetime_set.insert(item));
    }
    assert_eq!(lifetime_set.len(), 4);

    let models = [
        VirtualDisplayControlModel::IndexedPerMonitor,
        VirtualDisplayControlModel::CountBasedPool,
    ];
    let mut model_set = HashSet::new();
    for model in models {
        assert_serde_hash_copy(model);
        assert!(model_set.insert(model));
    }
    assert_eq!(model_set.len(), 2);
}

#[test]
fn resident_display_config_default_validate_and_normalize() {
    let default_cfg = ResidentDisplayConfig::default();
    assert!(!default_cfg.enabled);
    assert_eq!(default_cfg.count, 1);
    assert_eq!(default_cfg.width, 1920);
    assert_eq!(default_cfg.height, 1080);
    assert_eq!(default_cfg.refresh_hz, 60);
    assert!(default_cfg.validate().is_ok());

    let out_of_range_low = ResidentDisplayConfig {
        enabled: true,
        count: 0,
        width: 320,
        height: 240,
        refresh_hz: 15,
    };
    assert_eq!(
        out_of_range_low.validate().unwrap_err().code(),
        DomainErrorCode::InvalidArgument
    );
    let clamped_low = out_of_range_low.normalized();
    assert_eq!(
        clamped_low,
        ResidentDisplayConfig {
            enabled: true,
            count: 1,
            width: 640,
            height: 480,
            refresh_hz: 30,
        }
    );
    assert!(clamped_low.validate().is_ok());

    let out_of_range_high = ResidentDisplayConfig {
        enabled: false,
        count: 99,
        width: 15360,
        height: 8640,
        refresh_hz: 360,
    };
    assert_eq!(
        out_of_range_high.validate().unwrap_err().code(),
        DomainErrorCode::InvalidArgument
    );
    let clamped_high = out_of_range_high.normalized();
    assert_eq!(
        clamped_high,
        ResidentDisplayConfig {
            enabled: false,
            count: MAX_EXTEND_VIRTUAL_DISPLAYS as u8,
            width: 7680,
            height: 4320,
            refresh_hz: 240,
        }
    );
    assert!(clamped_high.validate().is_ok());

    // 验证逐字段独立越界均会触发校验错误
    let bad_width = ResidentDisplayConfig {
        width: 639,
        ..default_cfg
    };
    assert!(bad_width.validate().is_err());

    let bad_height = ResidentDisplayConfig {
        height: 4321,
        ..default_cfg
    };
    assert!(bad_height.validate().is_err());

    let bad_refresh = ResidentDisplayConfig {
        refresh_hz: 241,
        ..default_cfg
    };
    assert!(bad_refresh.validate().is_err());
}

#[test]
fn dummy_low_res_only_display_detection() {
    assert!(is_dummy_low_res_only_display(800, 600, &[]));
    assert!(is_dummy_low_res_only_display(
        1024,
        768,
        &[(640, 480), (800, 600), (1024, 768)]
    ));
    assert!(is_dummy_low_res_only_display(1024, 1024, &[(1024, 1024)]));

    // 任一维度超过 1024 即视为具备高清能力
    assert!(!is_dummy_low_res_only_display(1280, 720, &[(1280, 720)]));
    assert!(!is_dummy_low_res_only_display(
        800,
        600,
        &[(800, 600), (1920, 1080)]
    ));
    assert!(!is_dummy_low_res_only_display(800, 600, &[(768, 1280)]));
}
