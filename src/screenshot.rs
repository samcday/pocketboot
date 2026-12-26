use std::{
    io::{self, Write},
    time::Duration,
};

use flate2::{Compression, Crc, write::ZlibEncoder};

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Generous: the UI answers between two frames.
const UI_TIMEOUT: Duration = Duration::from_secs(5);

/// Rows of 8-bit red, green and blue, without padding.
pub(crate) struct Screenshot {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgb: Vec<u8>,
}

pub(crate) type Reply = async_channel::Sender<Result<Screenshot, String>>;

/// Asks the UI thread for a copy of the screen.
#[derive(Clone)]
pub(crate) struct Requester {
    requests: async_channel::Sender<crate::ui::Command>,
}

impl Requester {
    pub(crate) fn new(requests: async_channel::Sender<crate::ui::Command>) -> Self {
        Self { requests }
    }

    pub(crate) fn take(&self) -> io::Result<Screenshot> {
        let (reply, screenshot) = async_channel::bounded(1);
        self.requests
            .try_send(crate::ui::Command::Screenshot(reply))
            .map_err(|_| io::Error::other("the UI is not running"))?;
        let answer = async { screenshot.recv().await.ok() };
        let timeout = async {
            async_io::Timer::after(UI_TIMEOUT).await;
            None
        };
        async_io::block_on(futures_lite::future::or(answer, timeout))
            .ok_or_else(|| io::Error::other("the UI did not answer"))?
            .map_err(io::Error::other)
    }
}

impl Screenshot {
    pub(crate) fn to_png(&self) -> io::Result<Vec<u8>> {
        let mut header = Vec::with_capacity(13);
        header.extend_from_slice(&self.width.to_be_bytes());
        header.extend_from_slice(&self.height.to_be_bytes());
        // 8 bits per channel, RGB, default compression and filters, not interlaced.
        header.extend_from_slice(&[8, 2, 0, 0, 0]);

        let mut pixels = ZlibEncoder::new(Vec::new(), Compression::fast());
        for row in self.rgb.chunks_exact(self.width as usize * 3) {
            // Each row starts with its filter type: none.
            pixels.write_all(&[0])?;
            pixels.write_all(row)?;
        }

        let mut png = PNG_SIGNATURE.to_vec();
        push_chunk(&mut png, b"IHDR", &header)?;
        push_chunk(&mut png, b"IDAT", &pixels.finish()?)?;
        push_chunk(&mut png, b"IEND", &[])?;
        Ok(png)
    }
}

fn push_chunk(png: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) -> io::Result<()> {
    let length =
        u32::try_from(data.len()).map_err(|_| io::Error::other("PNG chunk is too large"))?;
    let mut crc = Crc::new();
    crc.update(name);
    crc.update(data);
    png.extend_from_slice(&length.to_be_bytes());
    png.extend_from_slice(name);
    png.extend_from_slice(data);
    png.extend_from_slice(&crc.sum().to_be_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use flate2::read::ZlibDecoder;

    use super::*;

    #[test]
    fn encodes_a_png() {
        let png = Screenshot {
            width: 2,
            height: 2,
            rgb: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
        }
        .to_png()
        .unwrap();

        assert_eq!(&png[..8], PNG_SIGNATURE);
        assert_eq!(&png[8..16], b"\0\0\0\x0dIHDR");
        assert_eq!(&png[16..29], &[0, 0, 0, 2, 0, 0, 0, 2, 8, 2, 0, 0, 0]);
        // The CRC of an empty IEND chunk is always the same.
        assert!(png.ends_with(b"\0\0\0\0IEND\xae\x42\x60\x82"));

        let length = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        assert_eq!(&png[37..41], b"IDAT");
        let mut rows = Vec::new();
        ZlibDecoder::new(&png[41..41 + length])
            .read_to_end(&mut rows)
            .unwrap();
        assert_eq!(rows, [0, 1, 2, 3, 4, 5, 6, 0, 7, 8, 9, 10, 11, 12]);
    }
}
