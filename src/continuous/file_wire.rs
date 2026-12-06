//! File clipboard records on the private desktop socket. Both endpoints
//! validate the same representation. No file system paths outside the
//! relative descriptor tree or arbitrary file handles cross this boundary.
use super::files::Message;
use anyhow::{bail, ensure, Result};
use ironrdp_cliprdr::pdu::{
    FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor, PackedFileList,
};
use ironrdp_core::{decode, encode_vec, IntoOwned};

pub(super) const MAX_MESSAGE: usize = 8 * 1024 * 1024;
pub(super) const MAX_FILES: usize = 10_000;
pub(super) const MAX_DATA: usize = 4 * 1024 * 1024;
const DESCRIPTOR: usize = 592;
const OFFER: u8 = 1;
const REQUEST: u8 = 2;
const REPLY: u8 = 3;
const CLEAR: u8 = 4;

fn component(s: &str) -> bool {
    !matches!(s, "" | "." | "..") && !s.contains(['/', '\\', ':', '\0'])
}

fn check_file(file: &FileDescriptor) -> Result<()> {
    // The fixed cFileName field allows 260 UTF-16 units including its NUL.
    let mut units = file.name.encode_utf16().take(260).count();
    ensure!(
        units < 260 && component(&file.name),
        "invalid clipboard file name"
    );
    if let Some(path) = &file.relative_path {
        units += 1 + path.encode_utf16().take(260).count();
        ensure!(
            units < 260 && path.split('\\').all(component),
            "invalid clipboard relative path"
        );
    }
    Ok(())
}

fn check_request(req: &FileContentsRequest) -> Result<()> {
    ensure!(
        req.data_id.is_some() && (0..MAX_FILES as i32).contains(&req.index),
        "invalid clipboard offer or index"
    );
    if req.flags == FileContentsFlags::SIZE {
        ensure!(
            req.position == 0 && req.requested_size == 8,
            "invalid size query"
        );
    } else {
        ensure!(
            req.flags == FileContentsFlags::RANGE
                && (1..=MAX_DATA as u32).contains(&req.requested_size)
                && req
                    .position
                    .checked_add(u64::from(req.requested_size))
                    .is_some(),
            "invalid clipboard byte range"
        );
    }
    Ok(())
}

// IronRDP decodes a PDU prefix. For IPC the complete record must be one PDU,
// including the exact six-byte partial header and no extra bytes.
fn check_header(body: &[u8]) -> Result<u16> {
    ensure!(body.len() >= 6, "short clipboard file header");
    let length = u32::from_le_bytes(body[2..6].try_into()?) as usize;
    ensure!(
        length == body.len() - 6,
        "wrong clipboard file payload length"
    );
    Ok(u16::from_le_bytes(body[..2].try_into()?))
}

impl Message {
    pub(super) fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        match self {
            Self::Offer(id, files) => {
                ensure!(
                    (1..=MAX_FILES).contains(&files.len()),
                    "invalid clipboard file count"
                );
                for file in files {
                    check_file(file)?;
                }
                out.reserve_exact(9 + DESCRIPTOR * files.len());
                out.push(OFFER);
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(&encode_vec(&PackedFileList {
                    files: files.clone(),
                })?);
            }
            Self::Request(req) => {
                check_request(req)?;
                out.push(REQUEST);
                out.extend_from_slice(&encode_vec(req)?);
            }
            Self::Reply(reply) => {
                ensure!(
                    reply.data().len() <= MAX_DATA
                        && (!reply.is_error() || reply.data().is_empty()),
                    "invalid clipboard file reply"
                );
                out.reserve_exact(11 + reply.data().len());
                out.push(REPLY);
                out.extend_from_slice(&encode_vec(reply)?);
            }
            Self::Clear => out.push(CLEAR),
        }
        ensure!(out.len() <= MAX_MESSAGE, "oversized clipboard file message");
        Ok(out)
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            (1..=MAX_MESSAGE).contains(&bytes.len()),
            "invalid clipboard file message length"
        );
        let body = &bytes[1..];
        match bytes[0] {
            OFFER => {
                ensure!(body.len() >= 8, "short clipboard offer");
                let id = u32::from_le_bytes(body[..4].try_into()?);
                let list = &body[4..];
                let count = u32::from_le_bytes(list[..4].try_into()?) as usize;
                ensure!(
                    (1..=MAX_FILES).contains(&count) && list.len() == 4 + count * DESCRIPTOR,
                    "invalid clipboard file list length"
                );
                let mut packed: PackedFileList = decode(list)?;
                // The private sender always uses this encoder. Reject hidden
                // data after the name terminator, reserved bytes or lossy UTF-16.
                ensure!(
                    encode_vec(&packed)? == list,
                    "noncanonical clipboard file list"
                );
                for file in &mut packed.files {
                    // PackedFileList leaves the full Windows wire path in
                    // name. Usually Cliprdr::process splits it at a later stage.
                    if let Some((path, name)) = file.name.rsplit_once('\\') {
                        file.relative_path = Some(path.to_owned());
                        file.name = name.to_owned();
                    }
                    check_file(file)?;
                }
                Ok(Self::Offer(id, packed.files))
            }
            REQUEST => {
                // All internal requests carry the 4-byte offer ID, even when
                // the external client did not negotiate clipboard locking.
                ensure!(
                    body.len() == 6 + 28 && check_header(body)? == 0,
                    "invalid file request header"
                );
                let req: FileContentsRequest = decode(body)?;
                check_request(&req)?;
                Ok(Self::Request(req))
            }
            REPLY => {
                ensure!(
                    (10..=10 + MAX_DATA).contains(&body.len()),
                    "invalid file reply size"
                );
                let flags = check_header(body)?;
                ensure!(
                    flags == 1 || (flags == 2 && body.len() == 10),
                    "invalid file reply status"
                );
                let reply: FileContentsResponse<'_> = decode(body)?;
                Ok(Self::Reply(reply.into_owned()))
            }
            CLEAR if body.is_empty() => Ok(Self::Clear),
            _ => bail!("unknown or malformed clipboard file message"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> FileContentsRequest {
        FileContentsRequest {
            stream_id: 3,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 1 << 33,
            requested_size: MAX_DATA as u32,
            data_id: Some(97),
        }
    }

    #[test]
    fn round_trip_nested_unicode_files_and_scoped_requests() {
        let files = vec![
            FileDescriptor::new("資料.txt")
                .with_relative_path("reports\\2026")
                .with_file_size(1 << 35),
            FileDescriptor::new("résumé🎵.txt"),
        ];
        let wire = Message::Offer(97, files.clone()).encode().unwrap();
        let Message::Offer(97, received) = Message::decode(&wire).unwrap() else {
            panic!()
        };
        assert_eq!(received, files);
        let mut req = request();
        for size in [false, true] {
            if size {
                req.flags = FileContentsFlags::SIZE;
                req.position = 0;
                req.requested_size = 8;
            }
            let wire = Message::Request(req.clone()).encode().unwrap();
            let Message::Request(received) = Message::decode(&wire).unwrap() else {
                panic!()
            };
            assert_eq!(received, req);
        }
        for reply in [
            FileContentsResponse::new_data_response(3, vec![1, 2, 3]),
            FileContentsResponse::new_size_response(3, 1 << 33),
            FileContentsResponse::new_error(3),
        ] {
            let wire = Message::Reply(reply.clone()).encode().unwrap();
            let Message::Reply(received) = Message::decode(&wire).unwrap() else {
                panic!()
            };
            assert_eq!(received, reply);
        }
        assert!(matches!(Message::decode(&[CLEAR]), Ok(Message::Clear)));
    }

    #[test]
    fn reject_partial_trailing_and_forged_records() {
        for message in [
            Message::Offer(2, vec![FileDescriptor::new("a")]),
            Message::Request(request()),
            Message::Reply(FileContentsResponse::new_size_response(3, 2)),
            Message::Clear,
        ] {
            let mut bytes = message.encode().unwrap();
            for n in 0..bytes.len() {
                assert!(Message::decode(&bytes[..n]).is_err());
            }
            bytes.push(0);
            assert!(Message::decode(&bytes).is_err());
        }
        assert!(Message::decode(&[111]).is_err());
        let mut offer = Message::Offer(0, vec![FileDescriptor::new("a")])
            .encode()
            .unwrap();
        *offer.last_mut().unwrap() = 1;
        assert!(Message::decode(&offer).is_err());
        offer[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Message::decode(&offer).is_err());
        let mut reply = Message::Reply(FileContentsResponse::new_size_response(4, 11))
            .encode()
            .unwrap();
        for invalid in [0, 2, 3, 255] {
            reply[1] = invalid;
            assert!(Message::decode(&reply).is_err());
        }
    }

    #[test]
    fn cap_requests_replies_and_reject_unsafe_paths_both_ways() {
        for req in [
            FileContentsRequest {
                data_id: None,
                ..request()
            },
            FileContentsRequest {
                index: MAX_FILES as i32,
                ..request()
            },
            FileContentsRequest {
                position: u64::MAX,
                ..request()
            },
            FileContentsRequest {
                requested_size: MAX_DATA as u32 + 1,
                ..request()
            },
            FileContentsRequest {
                flags: FileContentsFlags::SIZE,
                ..request()
            },
            FileContentsRequest {
                flags: FileContentsFlags::all(),
                ..request()
            },
        ] {
            let mut bytes = vec![REQUEST];
            bytes.extend_from_slice(&encode_vec(&req).unwrap());
            assert!(Message::decode(&bytes).is_err());
            assert!(Message::Request(req).encode().is_err());
        }
        for path in ["..", "dir\\..", "\\absolute", "c:", "a/b", "dir\\\\sub"] {
            let files = vec![FileDescriptor::new("file").with_relative_path(path)];
            let mut bytes = vec![OFFER, 1, 0, 0, 0];
            bytes.extend_from_slice(
                &encode_vec(&PackedFileList {
                    files: files.clone(),
                })
                .unwrap(),
            );
            assert!(Message::decode(&bytes).is_err());
            assert!(Message::Offer(1, files).encode().is_err());
        }
        let large = FileContentsResponse::new_data_response(1, vec![0; MAX_DATA + 1]);
        assert!(Message::Reply(large).encode().is_err());
        assert!(Message::decode(&vec![REPLY; 11 + MAX_DATA + 1]).is_err());
    }
}
