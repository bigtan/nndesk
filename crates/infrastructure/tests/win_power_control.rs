//! Windows 电源与安全控制适配（`SystemControlAdapter`）零副作用集成测试：
//! 验证 5 类电源/安全动作派发、权限错误透传（绝不假成功）、`InputLockGuard` 与 `SessionSystemControlGuard`
//! 的 Drop 自动解锁与隐私屏唤醒兜底，全程使用可注入模拟后端，严禁触发真实宿主机锁屏/关机/重启/熄屏。
//!
//! @author kongweiguang

use std::{
    error::Error,
    sync::{Arc, Mutex},
};

use nndesk_application::{AppError, RemotePowerAction};
use nndesk_infrastructure::{InfraError, SystemControlAdapter, SystemControlBackend};

type TestResult = Result<(), Box<dyn Error>>;

/// 零副作用观测型系统控制后端，用于精确断言调用序列与故障透传而不影响宿主机。
#[derive(Default)]
struct RecordingSystemControlBackend {
    events: Mutex<Vec<String>>,
    fail_lock_input_enable: bool,
    fail_lock_input_disable: bool,
    fail_send_sas: bool,
    fail_shutdown: bool,
}

impl RecordingSystemControlBackend {
    fn record(&self, event: impl Into<String>) -> Result<(), InfraError> {
        let mut guard = self.events.lock().map_err(|_| InfraError::SystemControl {
            action: "mock_lock",
            reason: "测试记录锁已中毒".to_owned(),
        })?;
        guard.push(event.into());
        Ok(())
    }

    fn snapshot(&self) -> Result<Vec<String>, Box<dyn Error>> {
        let guard = self.events.lock().map_err(|_| "mock lock poisoned")?;
        Ok(guard.clone())
    }
}

impl SystemControlBackend for RecordingSystemControlBackend {
    fn lock_screen(&self) -> Result<(), InfraError> {
        self.record("lock_screen")
    }

    fn sign_out(&self) -> Result<(), InfraError> {
        self.record("sign_out")
    }

    fn send_ctrl_alt_del(&self) -> Result<(), InfraError> {
        if self.fail_send_sas {
            return Err(InfraError::PermissionDenied {
                action: "send_ctrl_alt_del",
                reason: "模拟非系统服务上下文缺少 SendSAS 权限".to_owned(),
            });
        }
        self.record("send_ctrl_alt_del")
    }

    fn restart(&self) -> Result<(), InfraError> {
        self.record("restart")
    }

    fn shutdown(&self) -> Result<(), InfraError> {
        if self.fail_shutdown {
            return Err(InfraError::PermissionDenied {
                action: "shutdown",
                reason: "模拟缺少 SeShutdownPrivilege".to_owned(),
            });
        }
        self.record("shutdown")
    }

    fn set_remote_input_locked(&self, locked: bool) -> Result<(), InfraError> {
        if locked && self.fail_lock_input_enable {
            return Err(InfraError::PermissionDenied {
                action: "lock_remote_input",
                reason: "模拟 BlockInput 拒绝访问".to_owned(),
            });
        }
        if !locked && self.fail_lock_input_disable {
            return Err(InfraError::SystemControl {
                action: "lock_remote_input",
                reason: "模拟解除输入锁失败".to_owned(),
            });
        }
        self.record(format!("input_locked:{locked}"))
    }

    fn set_privacy_screen(&self, enabled: bool) -> Result<(), InfraError> {
        self.record(format!("privacy_screen:{enabled}"))
    }
}

/// 验证 5 种 `RemotePowerAction` 全部精准派发至后端，且权限不足错误被如实转换为 `AppError::PermissionDenied`。
#[test]
fn system_control_dispatches_all_power_actions_and_propagates_errors() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());

    adapter.execute_power_action(RemotePowerAction::LockScreen)?;
    adapter.execute_power_action(RemotePowerAction::SignOut)?;
    adapter.execute_power_action(RemotePowerAction::SendCtrlAltDel)?;
    adapter.execute_power_action(RemotePowerAction::Restart)?;
    adapter.execute_power_action(RemotePowerAction::Shutdown)?;

    assert_eq!(
        backend.snapshot()?,
        vec![
            "lock_screen",
            "sign_out",
            "send_ctrl_alt_del",
            "restart",
            "shutdown",
        ]
    );

    // 验证权限不足时严禁假成功，必须透传强类型权限拒绝错误。
    let denied_backend = Arc::new(RecordingSystemControlBackend {
        fail_send_sas: true,
        fail_shutdown: true,
        ..Default::default()
    });
    let denied_adapter = SystemControlAdapter::with_backend(denied_backend);
    let sas_err = denied_adapter
        .send_ctrl_alt_del()
        .err()
        .ok_or("缺少 SendSAS 权限时必须报错")?;
    assert!(matches!(
        AppError::from(sas_err),
        AppError::PermissionDenied(_)
    ));

    let shutdown_err = denied_adapter
        .shutdown()
        .err()
        .ok_or("缺少 SeShutdownPrivilege 时必须报错")?;
    assert!(matches!(
        AppError::from(shutdown_err),
        AppError::PermissionDenied(_)
    ));
    Ok(())
}

/// 验证 `InputLockGuard` 在作用域结束时自动调用 `BlockInput(FALSE)` 解锁，且显式 `release()` 不重复解锁。
#[test]
fn input_lock_guard_auto_unlocks_on_drop_and_explicit_release() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());

    {
        let _guard = adapter.acquire_input_lock_guard()?;
        assert!(adapter.is_remote_input_locked());
    }
    assert!(!adapter.is_remote_input_locked());
    assert_eq!(
        backend.snapshot()?,
        vec!["input_locked:true", "input_locked:false"]
    );

    let guard = adapter.acquire_input_lock_guard()?;
    assert!(adapter.is_remote_input_locked());
    guard.release()?;
    assert!(!adapter.is_remote_input_locked());
    assert_eq!(
        backend.snapshot()?,
        vec![
            "input_locked:true",
            "input_locked:false",
            "input_locked:true",
            "input_locked:false",
        ]
    );

    // 加锁失败时不能标记已锁定，也不应创建守卫。
    let failing = Arc::new(RecordingSystemControlBackend {
        fail_lock_input_enable: true,
        ..Default::default()
    });
    let fail_adapter = SystemControlAdapter::with_backend(failing);
    assert!(fail_adapter.acquire_input_lock_guard().is_err());
    assert!(!fail_adapter.is_remote_input_locked());
    Ok(())
}

/// 验证 `SessionSystemControlGuard` 退出时同时解除输入锁定与隐私黑屏、严格幂等，且单项失败不阻断其余恢复。
#[test]
fn session_control_guard_restores_input_lock_and_privacy_screen_resiliently() -> TestResult {
    let backend = Arc::new(RecordingSystemControlBackend::default());
    let adapter = SystemControlAdapter::with_backend(backend.clone());

    {
        let _guard = adapter.session_guard();
        adapter.set_remote_input_locked(true)?;
        adapter.set_privacy_screen(true)?;
        assert!(adapter.is_remote_input_locked());
        assert!(adapter.is_privacy_screen_enabled());
    }

    assert!(!adapter.is_remote_input_locked());
    assert!(!adapter.is_privacy_screen_enabled());
    assert_eq!(
        backend.snapshot()?,
        vec![
            "input_locked:true",
            "privacy_screen:true",
            "input_locked:false",
            "privacy_screen:false",
        ]
    );

    // 再次恢复严格幂等，不重复触发底层调用。
    adapter.restore_safe_defaults()?;
    assert_eq!(backend.snapshot()?.len(), 4);

    // 即使解锁键鼠失败，仍必须继续唤醒隐私黑屏，防止物理屏永久黑屏。
    let partial_backend = Arc::new(RecordingSystemControlBackend {
        fail_lock_input_disable: true,
        ..Default::default()
    });
    let partial_adapter = SystemControlAdapter::with_backend(partial_backend.clone());
    partial_adapter.set_remote_input_locked(true)?;
    partial_adapter.set_privacy_screen(true)?;
    let err = partial_adapter
        .restore_safe_defaults()
        .err()
        .ok_or("单项恢复失败时必须向上报告错误")?;
    assert!(matches!(AppError::from(err), AppError::Internal(_)));
    assert!(!partial_adapter.is_privacy_screen_enabled());
    assert_eq!(
        partial_backend.snapshot()?,
        vec![
            "input_locked:true",
            "privacy_screen:true",
            "privacy_screen:false",
        ]
    );
    Ok(())
}
