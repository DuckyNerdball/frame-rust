//! How large the picture of a scene or video is, for the library's filter **Resolution**. The
//! answer comes from the scene's own description and from the tables of a video; nothing is decoded.

use std::fs;
use std::io::{BufReader, ErrorKind, Read, Result, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::files::open_file;
use crate::sound::{
    HEADER_BYTES, MAX_PACKAGE_ENTRIES, be_number, be_u32, boxes, extension_in, find_box, read_moov,
    read_name, read_u32,
};
use crate::{SceneDocument, is_inside_relative, parse_vec2_str, read_file};

/// Largest `scene.json` that is read.
const MAX_SCENE_BYTES: u64 = 64 * 1024 * 1024;

/// Width and height of the canvas of the scene in `dir`, whose `project.json` names `file`. `None`
/// for a scene in 3D, which is drawn as large as the display.
#[must_use]
pub fn scene_dimensions(dir: &Path, file: &str) -> Option<(u32, u32)> {
    let file = file.trim().replace('\\', "/");
    let json = scene_package(dir, &file)
        .and_then(|package| packed_scene(&package, &file).ok())
        .or_else(|| {
            // One that is being made has no package yet.
            let file = if is_inside_relative(&file) && extension_in(Path::new(&file), &["json"]) {
                &file
            } else {
                "scene.json"
            };
            read_file(&dir.join(file), MAX_SCENE_BYTES).ok()
        })?;
    let scene = SceneDocument::parse_str(&String::from_utf8_lossy(&json)).ok()?;
    let canvas = scene.general.orthogonalprojection.as_ref()?;
    if canvas.width > 0 && canvas.height > 0 {
        return Some((canvas.width, canvas.height));
    }
    // `"auto": true` can leave the size out: the largest picture sets it.
    scene
        .objects
        .iter()
        .filter(|object| object.image.is_some())
        .filter_map(|object| parse_vec2_str(object.size.as_deref()?))
        .filter(|[width, height]| *width >= 1.0 && *height >= 1.0)
        .max_by(|a, b| (a[0] * a[1]).total_cmp(&(b[0] * b[1])))
        .map(|[width, height]| (width.round() as u32, height.round() as u32))
}

/// The package the player would open: named after the scene's file, `scene.pkg`, or any other.
fn scene_package(dir: &Path, file: &str) -> Option<PathBuf> {
    let mut packages: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| extension_in(path, &["pkg"]))
        .collect();
    packages.sort();
    let named = |stem: Option<&std::ffi::OsStr>| {
        packages
            .iter()
            .find(|path| stem.is_some() && path.file_stem() == stem)
    };
    named(Path::new(file).file_stem())
        .or_else(|| named(Some("scene".as_ref())))
        .or_else(|| packages.first())
        .cloned()
}

/// Reads the scene's description out of a package: `file`, else `scene.json`, else any JSON file
/// that is in no folder.
fn packed_scene(package: &Path, file: &str) -> Result<Vec<u8>> {
    let mut package = BufReader::new(open_file(package)?.0);
    if !read_name(&mut package)?.starts_with(b"PKGV") {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut best: Option<(u8, u32, u32)> = None;
    for _ in 0..read_u32(&mut package)?.min(MAX_PACKAGE_ENTRIES) {
        let name = read_name(&mut package)?;
        let (offset, length) = (read_u32(&mut package)?, read_u32(&mut package)?);
        let name = String::from_utf8_lossy(&name).replace('\\', "/");
        let name = name.trim_start_matches("./").trim_start_matches('/');
        let rank = if !extension_in(Path::new(name), &["json"]) {
            continue;
        } else if name.eq_ignore_ascii_case(file) {
            0
        } else if name.eq_ignore_ascii_case("scene.json") {
            1
        } else if !name.contains('/') && !name.eq_ignore_ascii_case("project.json") {
            2
        } else {
            continue;
        };
        if best.is_none_or(|(other, ..)| rank < other) {
            best = Some((rank, offset, length));
        }
    }
    let (_, offset, length) = best.ok_or(ErrorKind::NotFound)?;
    package.seek_relative(i64::from(offset))?;
    let mut json = Vec::new();
    package
        .take(u64::from(length).min(MAX_SCENE_BYTES))
        .read_to_end(&mut json)?;
    Ok(json)
}

/// Width and height of a video as it is shown: one filmed upright is higher than it is wide.
#[must_use]
pub fn video_dimensions(path: &Path) -> Option<(u32, u32)> {
    let (mut file, _) = open_file(path).ok()?;
    let mut header = Vec::new();
    file.by_ref()
        .take(HEADER_BYTES)
        .read_to_end(&mut header)
        .ok()?;
    let (width, height) = match header.as_slice() {
        [0x1a, 0x45, 0xdf, 0xa3, ..] => matroska_dimensions(&header),
        [b'R', b'I', b'F', b'F', ..] => {
            let at = find(&header, b"avih")?;
            le_u32(&header, at + 40).zip(le_u32(&header, at + 44))
        }
        [0x30, 0x26, 0xb2, 0x75, ..] => wmv_dimensions(&header),
        _ => mp4_dimensions(&mut file),
    }?;
    // The height of an AVI or WMV is negative when its rows are stored from the top.
    let height = if height > i32::MAX as u32 {
        height.wrapping_neg()
    } else {
        height
    };
    (width > 0 && height > 0).then_some((width, height))
}

/// The largest picture track, because a small one may only hold the cover.
fn mp4_dimensions(file: &mut (impl Read + Seek)) -> Option<(u32, u32)> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let moov = read_moov(file)?;
    boxes(&moov)
        .filter(|(name, _)| name == b"trak")
        .filter(|(_, track)| {
            find_box(track, &[b"mdia", b"hdlr"]).and_then(|hdlr| hdlr.get(8..12)) == Some(b"vide")
        })
        .filter_map(|(_, track)| {
            let header = find_box(track, &[b"tkhd"])?;
            // The matrix and the size are the last 44 bytes in both versions of the box.
            let matrix = if header.first()? == &1 { 52 } else { 40 };
            let (width, height) = (
                be_u32(header, matrix + 36)? >> 16,
                be_u32(header, matrix + 40)? >> 16,
            );
            let turned = be_u32(header, matrix)? == 0 && be_u32(header, matrix + 4)? != 0;
            Some(if turned {
                (height, width)
            } else {
                (width, height)
            })
        })
        .max_by_key(|(width, height)| u64::from(*width) * u64::from(*height))
}

/// The size in the picture track of a WebM or MKV.
fn matroska_dimensions(header: &[u8]) -> Option<(u32, u32)> {
    const SEGMENT: u32 = 0x1853_8067;
    const TRACKS: u32 = 0x1654_ae6b;
    const TRACK: u32 = 0xae;
    const VIDEO: u32 = 0xe0;
    let inside = |data, wanted| {
        elements(data)
            .find(|(id, _)| *id == wanted)
            .map(|(_, content)| content)
    };
    let number = |video, wanted| {
        inside(video, wanted).and_then(|bytes: &[u8]| u32::try_from(be_number(bytes)).ok())
    };
    let tracks = inside(inside(header, SEGMENT)?, TRACKS)?;
    elements(tracks)
        .filter(|(id, _)| *id == TRACK)
        .filter_map(|(_, track)| inside(track, VIDEO))
        .find_map(|video| number(video, 0xb0).zip(number(video, 0xba)))
}

/// The elements in a piece of a WebM or MKV, each with its number and content. One that goes on
/// after the end of the piece is cut there.
fn elements(data: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let id_length = rest.first()?.leading_zeros() as usize + 1;
        if id_length > 4 {
            return None;
        }
        let id = be_number(rest.get(..id_length)?) as u32;
        rest = &rest[id_length..];
        let length = rest.first()?.leading_zeros() as usize + 1;
        if length > 8 {
            return None;
        }
        // The first bit that is set tells the length; all bits after it set means "unknown".
        let mask = (1u64 << (7 * length)) - 1;
        let size = be_number(rest.get(..length)?) & mask;
        rest = &rest[length..];
        let end = if size == mask {
            rest.len()
        } else {
            usize::try_from(size).map_or(rest.len(), |size| size.min(rest.len()))
        };
        let content = &rest[..end];
        rest = &rest[end..];
        Some((id, content))
    })
}

/// The size in the description of the picture stream of a WMV.
fn wmv_dimensions(header: &[u8]) -> Option<(u32, u32)> {
    /// The stream type "video".
    const WMV_VIDEO: &[u8] = b"\xc0\xef\x19\xbc\x4d\x5b\xcf\x11\xa8\xfd\x00\x80\x5f\x5c\x44\x2b";
    let at = find(header, WMV_VIDEO)?;
    le_u32(header, at + 54).zip(le_u32(header, at + 58))
}

fn find(data: &[u8], wanted: &[u8]) -> Option<usize> {
    data.windows(wanted.len()).position(|part| part == wanted)
}

fn le_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of files, which goes away with it.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let name = format!("frame-scene-size-{name}-{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn scene(&self, file: &str) -> Option<(u32, u32)> {
            scene_dimensions(&self.0, file)
        }

        fn video(&self, content: &[u8]) -> Option<(u32, u32)> {
            let path = self.0.join("video");
            fs::write(&path, content).unwrap();
            video_dimensions(&path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn package(files: &[(&str, &str)]) -> Vec<u8> {
        let name = |name: &str| [&(name.len() as u32).to_le_bytes(), name.as_bytes()].concat();
        let mut index = [
            name("PKGV0001"),
            (files.len() as u32).to_le_bytes().to_vec(),
        ]
        .concat();
        let mut data = Vec::new();
        for (path, content) in files {
            index.extend(name(path));
            index.extend((data.len() as u32).to_le_bytes());
            index.extend((content.len() as u32).to_le_bytes());
            data.extend(content.as_bytes());
        }
        [index, data].concat()
    }

    fn canvas(width: u32, height: u32) -> String {
        format!(
            r#"{{"general":{{"orthogonalprojection":{{"width":{width},"height":{height}}}}},"objects":[]}}"#
        )
    }

    #[test]
    fn a_scene_is_as_large_as_its_canvas() {
        let folder = Folder::new("scene");
        assert_eq!(folder.scene("scene.json"), None);
        fs::write(folder.0.join("scene.json"), canvas(640, 480)).unwrap();
        assert_eq!(folder.scene("scene.json"), Some((640, 480)));
        assert_eq!(folder.scene("../scene.json"), Some((640, 480)));

        // The package goes first, and in it the file that the project names.
        let packed = package(&[
            ("other.json", &canvas(1, 1)),
            ("materials/a.json", &canvas(2, 2)),
            ("Scene.json", &canvas(3840, 2160)),
            ("gif.json", &canvas(500, 300)),
        ]);
        fs::write(folder.0.join("scene.pkg"), &packed).unwrap();
        assert_eq!(folder.scene("scene.json"), Some((3840, 2160)));
        assert_eq!(folder.scene("gif.json"), Some((500, 300)));
        assert_eq!(folder.scene("gone.json"), Some((3840, 2160)));
        let own = package(&[("a.json", &canvas(7, 8))]);
        fs::write(folder.0.join("gif.pkg"), own).unwrap();
        assert_eq!(folder.scene("gif.json"), Some((7, 8)));
        assert_eq!(folder.scene("scene.json"), Some((3840, 2160)));

        for end in 0..packed.len() {
            fs::write(folder.0.join("scene.pkg"), &packed[..end]).unwrap();
            folder.scene("scene.json");
        }
    }

    #[test]
    fn a_scene_without_a_size() {
        let folder = Folder::new("auto");
        let scene = |json: &str| {
            fs::write(folder.0.join("scene.json"), json).unwrap();
            folder.scene("scene.json")
        };
        // In 3D.
        assert_eq!(
            scene(r#"{"general":{"orthogonalprojection":null},"objects":[]}"#),
            None
        );
        assert_eq!(
            scene(
                r#"{"general":{"orthogonalprojection":{"auto":true}},"objects":[
                    {"image":"a.json","size":"10 10"},{"image":"b.json","size":"498 280"},
                    {"image":"c.json"},{"size":"900 900"}]}"#
            ),
            Some((498, 280))
        );
        assert_eq!(
            scene(r#"{"general":{"orthogonalprojection":{"auto":true}},"objects":[]}"#),
            None
        );
    }

    fn mp4_box(name: &[u8; 4], content: &[u8]) -> Vec<u8> {
        let size = (content.len() as u32 + 8).to_be_bytes();
        [&size, &name[..], content].concat()
    }

    fn track(kind: &[u8; 4], version: u8, turned: bool, (width, height): (u32, u32)) -> Vec<u8> {
        let mut header = vec![0; if version == 1 { 52 } else { 40 }];
        header[0] = version;
        let one = 0x1_0000u32;
        let matrix = if turned {
            [0, one, 0, one.wrapping_neg(), 0, 0, 0, 0, 1 << 30]
        } else {
            [one, 0, 0, 0, one, 0, 0, 0, 1 << 30]
        };
        for number in matrix.into_iter().chain([width << 16, height << 16]) {
            header.extend(number.to_be_bytes());
        }
        let handler = mp4_box(b"hdlr", &[&[0; 8], &kind[..], &[0; 12]].concat());
        let parts = [mp4_box(b"tkhd", &header), mp4_box(b"mdia", &handler)];
        mp4_box(b"trak", &parts.concat())
    }

    #[test]
    fn an_mp4_names_its_size_and_how_it_is_turned() {
        let folder = Folder::new("mp4");
        let file = |tracks: &[Vec<u8>]| {
            [
                mp4_box(b"ftyp", b"isom"),
                mp4_box(b"mdat", &[7; 99]),
                mp4_box(b"moov", &tracks.concat()),
            ]
            .concat()
        };
        for version in [0, 1] {
            let size = (1920, 1080);
            let upright = track(b"vide", version, false, size);
            assert_eq!(folder.video(&file(&[upright])), Some(size));
            let turned = track(b"vide", version, true, size);
            assert_eq!(folder.video(&file(&[turned])), Some((1080, 1920)));
        }
        let sound = track(b"soun", 0, false, (9000, 9000));
        let cover = track(b"vide", 0, false, (300, 300));
        let film = track(b"vide", 0, false, (2560, 1440));
        assert_eq!(folder.video(&file(std::slice::from_ref(&sound))), None);
        let whole = file(&[sound, cover, film]);
        assert_eq!(folder.video(&whole), Some((2560, 1440)));
        for end in 0..whole.len() {
            folder.video(&whole[..end]);
            for byte in [0, 0xff] {
                let mut broken = whole.clone();
                broken[end] = byte;
                folder.video(&broken);
            }
        }
    }

    #[test]
    fn webm_mkv_avi_and_wmv() {
        let folder = Folder::new("others");
        let webm = [
            &b"\x1a\x45\xdf\xa3\x83abc"[..],
            // The segment and the list of tracks, both of unknown length.
            b"\x18\x53\x80\x67\x01\xff\xff\xff\xff\xff\xff\xff",
            b"\xec\x82\xb0\xb0",
            b"\x16\x54\xae\x6b\xff",
            // A sound track, then one with a picture of 3840 x 2160.
            b"\xae\x84\xe1\x82\xb0\xb0",
            b"\xae\x40\x0d\xd7\x81\x01\xe0\x88\xb0\x82\x0f\x00\xba\x82\x08\x70",
        ]
        .concat();
        assert_eq!(folder.video(&webm), Some((3840, 2160)));
        for end in 0..webm.len() {
            folder.video(&webm[..end]);
            for byte in [0, 0xff] {
                let mut broken = webm.clone();
                broken[end] = byte;
                folder.video(&broken);
            }
        }

        let avi = |height: i32| {
            let size = [1280i32.to_le_bytes(), height.to_le_bytes()].concat();
            [
                &b"RIFF____AVI LIST____hdrlavih\x38\0\0\0"[..],
                &[0; 32],
                &size,
            ]
            .concat()
        };
        assert_eq!(folder.video(&avi(720)), Some((1280, 720)));
        assert_eq!(folder.video(&avi(-720)), Some((1280, 720)));
        assert_eq!(folder.video(&avi(0)), None);

        let wmv = [
            &b"\x30\x26\xb2\x75\x8e\x66\xcf\x11"[..],
            b"\xc0\xef\x19\xbc\x4d\x5b\xcf\x11\xa8\xfd\x00\x80\x5f\x5c\x44\x2b",
            &[0; 38],
            b"\x40\x06\0\0\x84\x03\0\0",
        ]
        .concat();
        assert_eq!(folder.video(&wmv), Some((1600, 900)));
        assert_eq!(folder.video(&wmv[..69]), None);
        assert_eq!(folder.video(b""), None);
    }
}
