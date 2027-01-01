//! How large a wallpaper is, for the library's filter **Resolution** and for sorting by **Size on
//! disk**: its picture in pixels and its files in bytes.

use std::fs;
use std::path::Path;

use frame_scene::{
    StreamManifest, VIDEO_EXTENSIONS, WallpaperProject, WallpaperType, is_inside_relative,
    is_stream_wallpaper_dir, scene_dimensions, video_dimensions,
};
use image::{ImageDecoder, ImageReader, metadata::Orientation};
use serde::Serialize;

const PICTURE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "bmp", "gif"];
/// Most files and folders counted in one wallpaper.
const MAX_FILES: usize = 100_000;

/// The size of one wallpaper.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Measured {
    /// Length of all its files together.
    pub bytes: u64,
    /// Width and height of the picture. `None` for what has no size of its own, such as a web page,
    /// and for a file that cannot be read.
    pub pixels: Option<(u32, u32)>,
}

/// Measures the wallpaper at `path`, its folder or a single file. Only the start or the tables of
/// its files are read, but all of a JPEG.
#[must_use]
pub fn measure(path: &Path) -> Measured {
    Measured {
        bytes: bytes_on_disk(path),
        pixels: pixels(path),
    }
}

fn bytes_on_disk(path: &Path) -> u64 {
    let Ok(meta) = fs::metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    let mut folders = vec![path.to_path_buf()];
    let (mut bytes, mut seen) = (0u64, 0);
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            seen += 1;
            if seen > MAX_FILES {
                return bytes;
            }
            // What a link points to is not part of the wallpaper.
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => folders.push(entry.path()),
                Ok(kind) if kind.is_file() => {
                    bytes = bytes.saturating_add(entry.metadata().map_or(0, |meta| meta.len()));
                }
                _ => {}
            }
        }
    }
    bytes
}

fn pixels(path: &Path) -> Option<(u32, u32)> {
    if !path.is_dir() {
        return file_pixels(path);
    }
    let project = WallpaperProject::load_or_infer_from_dir(path)?;
    if project.wallpaper_type() != WallpaperType::Preset {
        return folder_pixels(path, &project);
    }
    // A preset plays another wallpaper, which lies beside it.
    let base = path.with_file_name(
        project
            .preset_target()
            .filter(|id| is_inside_relative(id))?,
    );
    folder_pixels(&base, &WallpaperProject::load_or_infer_from_dir(&base)?)
}

fn folder_pixels(dir: &Path, project: &WallpaperProject) -> Option<(u32, u32)> {
    if is_stream_wallpaper_dir(dir) {
        // The quality it was added with; the site may send less.
        let height = StreamManifest::load_from_dir(dir)
            .ok()?
            .parsed_quality()
            .max_height();
        return Some((height * 16 / 9, height));
    }
    let file = project.file.trim();
    if project.wallpaper_type() == WallpaperType::Scene {
        return scene_dimensions(dir, file);
    }
    is_inside_relative(file)
        .then(|| dir.join(file))
        .and_then(|file| file_pixels(&file))
}

fn file_pixels(path: &Path) -> Option<(u32, u32)> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    if VIDEO_EXTENSIONS.contains(&extension.as_str()) {
        return video_dimensions(path);
    }
    // Opening a pipe would wait for ever.
    if !PICTURE_EXTENSIONS.contains(&extension.as_str()) || !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    // A photo taken upright is stored lying down, with a note to turn it.
    let turned = matches!(
        decoder.orientation(),
        Ok(Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH)
    );
    Some(if turned {
        (height, width)
    } else {
        (width, height)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Library(PathBuf);

    impl Library {
        fn new(name: &str) -> Self {
            let name = format!("frame-ui-measure-{name}-{}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }

        fn add(&self, path: &str, content: impl AsRef<[u8]>) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        fn picture(&self, path: &str, width: u32, height: u32) {
            self.add(path, "");
            image::RgbImage::new(width, height)
                .save(self.0.join(path))
                .unwrap();
        }

        fn pixels(&self, path: &str) -> Option<(u32, u32)> {
            measure(&self.0.join(path)).pixels
        }

        fn bytes(&self, path: &str) -> u64 {
            measure(&self.0.join(path)).bytes
        }
    }

    impl Drop for Library {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pictures_as_files_and_in_folders() {
        let library = Library::new("pictures");
        for name in ["a.png", "a.jpg", "a.webp", "a.bmp", "a.gif"] {
            library.picture(name, 40, 30);
            assert_eq!(library.pixels(name), Some((40, 30)), "{name}");
        }
        library.add("broken.png", "no picture");
        assert_eq!(library.pixels("broken.png"), None);
        assert_eq!(library.pixels("gone.png"), None);

        library.picture("folder/b.png", 20, 50);
        library.add("folder/project.json", r#"{"type":"image","file":"b.png"}"#);
        assert_eq!(library.pixels("folder"), Some((20, 50)));
        library.add(
            "outside/project.json",
            r#"{"type":"image","file":"../a.png"}"#,
        );
        assert_eq!(library.pixels("outside"), None);
    }

    #[test]
    fn a_photo_that_is_to_be_turned() {
        let library = Library::new("photo");
        library.picture("a.jpg", 40, 30);
        let jpeg = fs::read(library.0.join("a.jpg")).unwrap();
        // An Exif block with one entry: orientation 6, a quarter turn.
        let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        library.add("b.jpg", [&jpeg[..2], exif, &jpeg[2..]].concat());
        assert_eq!(library.pixels("b.jpg"), Some((30, 40)));
    }

    #[test]
    fn scenes_presets_streams_and_what_has_no_size() {
        let library = Library::new("kinds");
        library.add(
            "scene/project.json",
            r#"{"type":"scene","file":"scene.json"}"#,
        );
        library.add(
            "scene/scene.json",
            r#"{"general":{"orthogonalprojection":{"width":3840,"height":2160}}}"#,
        );
        assert_eq!(library.pixels("scene"), Some((3840, 2160)));
        library.add(
            "preset/project.json",
            r#"{"type":"preset","dependency":"scene"}"#,
        );
        assert_eq!(library.pixels("preset"), Some((3840, 2160)));
        library.add(
            "lost/project.json",
            r#"{"type":"preset","dependency":"../kinds/scene"}"#,
        );
        assert_eq!(library.pixels("lost"), None);

        library.add("web/project.json", r#"{"type":"web","file":"index.html"}"#);
        library.add("web/index.html", "");
        assert_eq!(library.pixels("web"), None);
        assert_eq!(measure(&library.0.join("gone")), Measured::default());
    }

    #[test]
    fn all_files_of_a_folder_count() {
        let library = Library::new("bytes");
        library.add("web/index.html", "12345");
        library.add("web/a/b/c.js", "123");
        library.add("other.bin", "1234567");
        assert_eq!(library.bytes("web"), 8);
        assert_eq!(library.bytes("other.bin"), 7);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&library.0, library.0.join("web/loop")).unwrap();
            symlink(library.0.join("other.bin"), library.0.join("web/link")).unwrap();
            assert_eq!(library.bytes("web"), 8);
        }
    }

    #[test]
    fn the_window_gets_a_pair_or_nothing() {
        let json = |pixels| serde_json::to_string(&Measured { bytes: 5, pixels }).unwrap();
        assert_eq!(json(Some((1, 2))), r#"{"bytes":5,"pixels":[1,2]}"#);
        assert_eq!(json(None), r#"{"bytes":5,"pixels":null}"#);
    }
}
