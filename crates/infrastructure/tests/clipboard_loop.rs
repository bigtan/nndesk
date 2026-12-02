//! 剪贴板防回环与图文双向同步集成测试：使用确定性内存后端验证文本与 PNG 图像防回环、
//! 像素级跨重编码抑制以及本地新复制放行，绝不污染宿主机真实剪贴板。
//!
//! @author kongweiguang

use std::{error::Error, sync::Arc};

use nndesk_application::ports::system::{ClipboardPayload, ClipboardPort};
use nndesk_infrastructure::{
    MemoryClipboardBackend, SystemClipboardPort, canonical_clipboard_digest, decode_png_to_rgba,
    encode_rgba_to_png,
};

type TestResult = Result<(), Box<dyn Error>>;

/// 构造指定颜色的 2x2 RGBA8 测试 PNG 图像字节。
fn sample_png(rgba_pixel: [u8; 4]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut pixels = Vec::with_capacity(2 * 2 * 4);
    for _ in 0..4 {
        pixels.extend_from_slice(&rgba_pixel);
    }
    Ok(encode_rgba_to_png(2, 2, &pixels)?)
}

/// 验证远端文本写入后本机读取自动抑制回环，直到本地用户复制新文本才恢复上报。
#[tokio::test]
async fn clipboard_suppresses_remote_text_echo_until_local_change() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());

    let remote_text = ClipboardPayload::Text("来自远端的剪贴板文本".to_owned());
    port.write(&remote_text).await?;
    assert_eq!(
        port.last_suppressed_digest()?,
        Some(canonical_clipboard_digest(&remote_text)?)
    );

    // 多次读取同一远端写入内容均被抑制，阻断双向同步死循环。
    assert_eq!(port.read().await?, None);
    assert_eq!(port.read().await?, None);

    // 模拟本地用户复制新文本：立即放行并清除对远端写入的抑制标记。
    let local_text = ClipboardPayload::Text("本机用户新复制的文本".to_owned());
    backend.simulate_local_copy(Some(local_text.clone()))?;
    assert_eq!(port.read().await?, Some(local_text));
    assert_eq!(port.last_suppressed_digest()?, None);
    Ok(())
}

/// 验证图像写入即使经过平台 DIB/PNG 重新编码，仍可依据规范 RGBA8 BLAKE3 摘要准确抑制回环。
#[tokio::test]
async fn clipboard_suppresses_remote_image_echo_across_reencode() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::with_png_reencode_simulation());
    let port = SystemClipboardPort::with_backend(backend.clone());

    let red_png = sample_png([255, 0, 0, 255])?;
    let remote_image = ClipboardPayload::ImagePng(red_png);
    port.write(&remote_image).await?;

    // 远端写入图像回读时必须被抑制。
    assert_eq!(port.read().await?, None);

    // 本地用户截图产生不同颜色的新图像后，必须正常读出且像素无损还原。
    let blue_png = sample_png([0, 64, 255, 255])?;
    backend.simulate_local_copy(Some(ClipboardPayload::ImagePng(blue_png)))?;
    let read_back = port.read().await?.ok_or("本地新图像必须被读出")?;
    match read_back {
        ClipboardPayload::ImagePng(bytes) => {
            let (w, h, rgba) = decode_png_to_rgba(&bytes)?;
            assert_eq!((w, h), (2, 2));
            assert_eq!(&rgba[..4], &[0, 64, 255, 255]);
        }
        ClipboardPayload::Text(_) => return Err("期望读取到图像载荷".into()),
    }
    Ok(())
}

/// 验证 `poll_changed` 既抑制远端回环，又对未变化的本地剪贴板去重避免重复广播。
#[tokio::test]
async fn clipboard_poll_changed_deduplicates_unchanged_local_content() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend.clone());

    let local_first = ClipboardPayload::Text("first-copy".to_owned());
    backend.simulate_local_copy(Some(local_first.clone()))?;
    assert_eq!(port.poll_changed().await?, Some(local_first));
    assert_eq!(port.poll_changed().await?, None);

    let local_second = ClipboardPayload::Text("second-copy".to_owned());
    backend.simulate_local_copy(Some(local_second.clone()))?;
    assert_eq!(port.poll_changed().await?, Some(local_second));
    Ok(())
}

/// 验证损坏的 PNG 字节在写入时即被校验拦截，不会污染剪贴板或抑制状态。
#[tokio::test]
async fn clipboard_rejects_corrupt_png_payload() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend);

    let invalid = ClipboardPayload::ImagePng(b"not-a-valid-png".to_vec());
    assert!(port.write(&invalid).await.is_err());
    assert_eq!(port.last_suppressed_digest()?, None);
    Ok(())
}

/// 计算标准 PNG 块（chunk type + data）的 IEEE CRC32，用于构造合法 IHDR 头测试解压炸弹门禁。
fn png_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// 回归测试：构造带合法 CRC 的极小 PNG IHDR 声明 `10000x10000` 超大尺寸，验证解码前即被尺寸/内存上限拦截。
#[test]
fn clipboard_rejects_png_decompression_bomb_before_allocating() -> TestResult {
    let mut bomb = Vec::new();
    // PNG 文件签名（8 字节）
    bomb.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    // 合法 IHDR 块（宽 10000、高 10000、8-bit RGBA）
    let mut ihdr = Vec::with_capacity(17);
    ihdr.extend_from_slice(b"IHDR");
    ihdr.extend_from_slice(&10_000u32.to_be_bytes());
    ihdr.extend_from_slice(&10_000u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    bomb.extend_from_slice(&13u32.to_be_bytes());
    bomb.extend_from_slice(&ihdr);
    bomb.extend_from_slice(&png_crc32(&ihdr).to_be_bytes());

    let err = decode_png_to_rgba(&bomb)
        .err()
        .ok_or("10000x10000 超大尺寸 PNG 必须在解码前被拦截")?;
    assert!(
        err.to_string().contains("尺寸")
            || err.to_string().contains("limits")
            || err.to_string().contains("头部"),
        "错误应明确指出尺寸或头部上限限制：{err}"
    );
    Ok(())
}

/// 回归测试：高并发交替执行远端 `write` 与本地轮询 `read`/`poll_changed`，验证绝不发生 TOCTOU 回环泄漏。
#[tokio::test]
async fn clipboard_concurrent_write_and_poll_never_leaks_remote_echo() -> TestResult {
    let backend = Arc::new(MemoryClipboardBackend::new());
    let port = SystemClipboardPort::with_backend(backend);

    let writer_port = port.clone();
    let writer = tokio::spawn(async move {
        for idx in 0..40u32 {
            let payload = ClipboardPayload::Text(format!("remote-sync-payload-{idx}"));
            writer_port.write(&payload).await?;
        }
        Ok::<(), nndesk_application::AppError>(())
    });

    let reader_port = port.clone();
    let reader = tokio::spawn(async move {
        for _ in 0..80u32 {
            if let Some(leaked) = reader_port.read().await.map_err(|err| err.to_string())? {
                return Err(format!("并发轮询错误回读到远端写入内容：{leaked:?}"));
            }
            if let Some(leaked) = reader_port
                .poll_changed()
                .await
                .map_err(|err| err.to_string())?
            {
                return Err(format!("并发增量轮询错误回读到远端写入内容：{leaked:?}"));
            }
        }
        Ok::<(), String>(())
    });

    writer.await??;
    reader.await?.map_err(std::io::Error::other)?;
    Ok(())
}
