//! A validated pixel size is immutable for the entire authenticated session.
//! Check dimensions again at the worker boundary before allocating a frame.
use anyhow::{ensure, Context, Result};
use ironrdp_server::DesktopSize;
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Resolution {
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Session {
    pub id: u64,
    pub size: Resolution,
}

impl Resolution {
    pub const DEFAULT: Self = Self {
        width: 1920,
        height: 1080,
    };
    pub const MAX_EDGE: u16 = 4096;
    const MAX_PIXELS: u32 = 4096 * 2160;

    pub fn new(width: u16, height: u16) -> Result<Self> {
        ensure!(
            (800..=Self::MAX_EDGE).contains(&width)
                && (600..=Self::MAX_EDGE).contains(&height)
                && width % 2 == 0 && height % 2 == 0
                && u32::from(width) * u32::from(height) <= Self::MAX_PIXELS,
            "unsupported resolution (use even sides within 800x600 to 4096x4096 and at most 8847360 pixels)"
        );
        Ok(Self { width, height })
    }

    pub fn parse(s: &str) -> Result<Self> {
        let (w, h) = s.split_once('x').context("expected WIDTHxHEIGHT or auto")?;
        let size = Self::new(w.parse()?, h.parse()?)?;
        ensure!(
            s == format!("{}x{}", size.width, size.height),
            "use decimal WIDTHxHEIGHT"
        );
        Ok(size)
    }

    pub fn requested(client: DesktopSize) -> Result<Self> {
        // NV12 chroma is sampled in 2x2 blocks. Trim a single odd edge.
        Self::new(client.width & !1, client.height & !1)
    }

    pub fn desktop(self) -> DesktopSize {
        DesktopSize {
            width: self.width,
            height: self.height,
        }
    }
    pub fn stride(self) -> usize {
        usize::from(self.width) * 4
    }
    pub fn bytes(self) -> usize {
        self.stride() * usize::from(self.height)
    }

    pub fn header(self) -> [u8; 8] {
        let mut header = *b"MR02....";
        header[4..6].copy_from_slice(&self.width.to_le_bytes());
        header[6..].copy_from_slice(&self.height.to_le_bytes());
        header
    }
    pub async fn read(stream: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        let mut buf = [0; 8];
        stream.read_exact(&mut buf).await?;
        ensure!(&buf[..4] == b"MR02", "unsupported console handshake");
        Self::new(
            u16::from_le_bytes([buf[4], buf[5]]),
            u16::from_le_bytes([buf[6], buf[7]]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn sizes_cross_the_worker_boundary_without_truncation() {
        for (width, height) in [
            (800, 600),
            (1366, 768),
            (1920, 1080),
            (2560, 1440),
            (3038, 1520),
            (3840, 2160),
            (4096, 2160),
            (1440, 2560),
        ] {
            let size = Resolution::new(width, height).unwrap();
            assert_eq!(size.bytes(), usize::from(width) * usize::from(height) * 4);
            assert_eq!(
                Resolution::read(&mut size.header().as_slice())
                    .await
                    .unwrap(),
                size
            );
        }
        for mut bad in [
            b"MR01....".as_slice(),
            b"MR02",
            b"MR02\xff\xff\xff\xff",
            b"MR02\x00\x10\x00\x10",
        ] {
            assert!(Resolution::read(&mut bad).await.is_err());
        }
    }
    #[test]
    fn validate_config_and_align_client_edges() {
        for bad in [
            "800x599",
            "0x0",
            "0800x600",
            "+800x600",
            "4096x4096",
            "1921x1080",
            "800x601",
            "4098x600",
            "800x4098",
            "65535x65535",
            "auto",
            "",
            "1920x1080x2",
        ] {
            assert!(Resolution::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(
            Resolution::requested(DesktopSize {
                width: 1921,
                height: 1081
            })
            .unwrap(),
            Resolution::DEFAULT
        );
    }
}
