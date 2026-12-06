//! Local-only pixel transport. Nothing from a client controls an allocation.
//! Each record is a fixed header followed by tightly packed BGRA rows.
use super::{HEIGHT, WIDTH};
use anyhow::{ensure, Result};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

#[derive(Clone)]
pub struct Frame {
    pub epoch: u64,
    pub bgra: Vec<u8>,
}
type Pictures = watch::Sender<Option<Arc<Frame>>>;
const LINE: usize = WIDTH as usize * 4;
const SIZE: usize = HEIGHT as usize * LINE;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct Rect {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
}

impl Rect {
    fn check(self) -> Result<Self> {
        ensure!(
            self.w > 0
                && self.h > 0
                && self.w <= WIDTH
                && self.h <= HEIGHT
                && self.x <= WIDTH - self.w
                && self.y <= HEIGHT - self.h,
            "invalid worker rectangle"
        );
        Ok(self)
    }
    fn header(self) -> [u8; 12] {
        let mut b = *b"MR01........";
        for (p, v) in b[4..]
            .chunks_exact_mut(2)
            .zip([self.x, self.y, self.w, self.h])
        {
            p.copy_from_slice(&v.to_le_bytes());
        }
        b
    }
    fn parse(b: &[u8; 12]) -> Result<Self> {
        ensure!(&b[..4] == b"MR01", "wrong worker protocol");
        let at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        Self {
            x: at(4),
            y: at(6),
            w: at(8),
            h: at(10),
        }
        .check()
    }
    fn row(self) -> usize {
        self.w as usize * 4
    }
    fn patch(self, dst: &mut [u8], src: &[u8]) {
        let off = usize::from(self.y) * LINE + usize::from(self.x) * 4;
        let row = self.row();
        for (i, line) in src.chunks_exact(row).enumerate() {
            let k = off + i * LINE;
            dst[k..k + row].copy_from_slice(line);
        }
    }
}

pub async fn send_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
    stride: usize,
    data: &[u8],
) -> Result<()> {
    let rect = Rect {
        x,
        y,
        w: width,
        h: height,
    }
    .check()?;
    let row = rect.row();
    let count = height as usize;
    ensure!(
        stride >= row && data.len() >= row && (count - 1) <= (data.len() - row) / stride,
        "invalid pixel stride"
    );
    w.write_all(&rect.header()).await?;
    if stride == row {
        w.write_all(&data[..row * count]).await?;
    } else {
        for line in data.chunks(stride).take(count) {
            w.write_all(&line[..row]).await?;
        }
    }
    Ok(())
}

// Cancellable only by closing the entire source connection. Never reuse
// pixels from a previous worker, even if the first new message is a tile.
pub async fn receive<R: AsyncRead + Unpin>(
    mut r: R,
    pictures: &Pictures,
    epoch: u64,
) -> Result<()> {
    let mut payload = Vec::new();
    loop {
        let mut header = [0u8; 12];
        r.read_exact(&mut header).await?;
        let rect = Rect::parse(&header)?;
        payload.resize(rect.row() * usize::from(rect.h), 0);
        r.read_exact(&mut payload).await?;
        pictures.send_modify(|slot| {
            if slot.as_ref().is_none_or(|f| f.epoch != epoch) {
                *slot = Some(Arc::new(Frame {
                    epoch,
                    bgra: vec![0; SIZE],
                }));
            }
            let frame = Arc::make_mut(slot.as_mut().unwrap());
            rect.patch(&mut frame.bgra, &payload);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_out_of_bounds_or_zero_rectangles() {
        for (x, y, w, h) in [
            (1, 0, WIDTH, 1),
            (0, 1, 1, HEIGHT),
            (65535, 0, 2, 1),
            (0, 0, 0, 1),
            (0, 0, 1, 0),
            (0, 0, 65535, 65535),
        ] {
            assert!(Rect::parse(&Rect { x, y, w, h }.header()).is_err());
        }
        assert!(Rect::parse(&[0; 12]).is_err());
    }
    #[tokio::test]
    async fn stride_and_handoff_do_not_leak_old_pixels() {
        let (tx, rx) = watch::channel(None);
        let mut first = Vec::new();
        send_frame(&mut first, 0, 0, 1, 2, 6, &[1, 2, 3, 4, 99, 99, 5, 6, 7, 8])
            .await
            .unwrap();
        assert!(receive(first.as_slice(), &tx, 1).await.is_err()); // EOF
        let a = rx.borrow().clone().unwrap();
        assert_eq!(&a.bgra[..4], &[1, 2, 3, 4]);
        assert_eq!(&a.bgra[LINE..LINE + 4], &[5, 6, 7, 8]);
        let mut second = Vec::new();
        send_frame(&mut second, WIDTH - 1, HEIGHT - 1, 1, 1, 4, &[9; 4])
            .await
            .unwrap();
        assert!(receive(second.as_slice(), &tx, 2).await.is_err());
        let b = rx.borrow().clone().unwrap();
        assert_eq!(b.epoch, 2);
        assert_eq!(&b.bgra[SIZE - 4..], &[9; 4]);
        assert!(b.bgra[..SIZE - 4].iter().all(|&v| v == 0));
        assert!(send_frame(&mut second, 0, 0, 1, 2, usize::MAX, &[1; 8])
            .await
            .is_err());
    }
}
