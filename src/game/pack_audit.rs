// SPDX-License-Identifier: GPL-3.0-only
//! Read-only resource pack inventory. A name match is not proof of unsafe content.
use std::{
    fs::{self, Metadata, OpenOptions},
    io::{BufReader, Read, Seek},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf, Prefix},
};
use windows::{
    Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        GetDriveTypeW,
    },
    core::PCWSTR,
};

const MAX_ENTRIES: usize = 32_768;
const MAX_DEPTH: usize = 20;
const MAX_CANDIDATES: usize = 128;
const PER_ARCHIVE: u64 = 16 << 20;
const TOTAL_ARCHIVES: u64 = 128 << 20;
const DRIVE_FIXED: u32 = 3;

#[derive(Default)]
pub struct Report {
    pub candidates: Vec<PathBuf>,
    pub entries: usize,
    pub skipped: usize,
    archive_bytes: u64,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Zone {
    Root,
    Users,
    Profile,
    Games,
    Mojang,
    Worlds,
    World,
    Pack,
}

// Never walk game binaries, purchase caches, account files or world database contents.
fn next(zone: Zone, name: &str) -> Option<Zone> {
    use Zone::*;
    match (zone, name) {
        (Root, "users") => Some(Users),
        (Users, _) => Some(Profile),
        (Root | Profile, "games") => Some(Games),
        (Games, "com.mojang") => Some(Mojang),
        (Mojang, "minecraftworlds") => Some(Worlds),
        (Worlds, _) => Some(World),
        (
            Mojang | World,
            "resource_packs" | "development_resource_packs" | "server_resource_packs",
        ) => Some(Pack),
        (Pack, _) => Some(Pack),
        _ => None,
    }
}

fn local(meta: &Metadata) -> bool {
    meta.file_attributes() & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_OFFLINE.0) == 0
}

fn safe_root(path: &Path) -> bool {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return false;
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return false;
    };
    if parts.next() != Some(Component::RootDir) {
        return false;
    }
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    if unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) } != DRIVE_FIXED {
        return false;
    }
    let mut current = PathBuf::from(format!("{}:\\", letter as char));
    for part in parts {
        let Component::Normal(name) = part else {
            return false;
        };
        current.push(name);
        if !fs::symlink_metadata(&current).is_ok_and(|m| local(&m)) {
            return false;
        }
    }
    current.parent().is_some()
}

fn archive_name(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        ["mcpack", "mcaddon", "mcworld", "zip"]
            .iter()
            .any(|x| ext.eq_ignore_ascii_case(x))
    })
}

impl Report {
    fn visit(&mut self, path: &Path, zone: Zone, depth: usize) {
        if depth > MAX_DEPTH
            || self.entries >= MAX_ENTRIES
            || self.candidates.len() >= MAX_CANDIDATES
        {
            self.skipped += 1;
            return;
        }
        self.entries += 1;
        let Ok(meta) = fs::symlink_metadata(path) else {
            self.skipped += 1;
            return;
        };
        if !local(&meta) {
            self.skipped += 1;
            return;
        }
        if meta.is_dir() {
            let Ok(dir) = fs::read_dir(path) else {
                self.skipped += 1;
                return;
            };
            for child in dir {
                if self.entries >= MAX_ENTRIES || self.candidates.len() >= MAX_CANDIDATES {
                    self.skipped += 1;
                    break;
                }
                let Ok(child) = child else {
                    self.skipped += 1;
                    continue;
                };
                if let Some(target) = next(
                    zone,
                    &child.file_name().to_string_lossy().to_ascii_lowercase(),
                ) {
                    self.visit(&child.path(), target, depth + 1);
                } else {
                    self.entries += 1;
                }
            }
        } else if meta.is_file() && zone == Zone::Pack {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.eq_ignore_ascii_case("content.zipe") {
                self.candidates.push(path.to_owned());
            } else if archive_name(&name) {
                if !self.archive(path, meta.len()) {
                    self.skipped += 1;
                }
            } else if depth == 0 {
                // An explicit standalone file of an unsupported type isn't a completed scan.
                self.skipped += 1;
            }
        }
    }

    fn archive(&mut self, path: &Path, size: u64) -> bool {
        if size > PER_ARCHIVE || self.archive_bytes + size > TOTAL_ARCHIVES {
            return false;
        }
        self.archive_bytes += size;
        let Ok(file) = OpenOptions::new()
            .read(true)
            .share_mode(windows::Win32::Storage::FileSystem::FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
        else {
            return false;
        };
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && local(&m) && m.len() == size)
        {
            return false;
        }
        self.directory(path, BufReader::new(file))
    }

    fn directory(&mut self, path: &Path, reader: impl Read + Seek) -> bool {
        let Ok(zip) = zip::ZipArchive::new(reader) else {
            return false;
        };
        if zip.len() > MAX_ENTRIES.saturating_sub(self.entries) {
            return false;
        }
        // Inspect the directory only. Never inflate, write, or load nested content.
        for name in zip.file_names() {
            self.entries += 1;
            let Ok(name) = name else {
                self.skipped += 1;
                continue;
            };
            let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
            if base.eq_ignore_ascii_case("content.zipe") {
                self.candidates.push(path.to_owned());
                break;
            }
            if archive_name(base) {
                self.skipped += 1;
            }
        }
        true
    }
}

pub fn inspect(path: &Path, data_root: bool) -> Report {
    let mut result = Report::default();
    if safe_root(path) && (!data_root || path.is_dir()) {
        result.visit(path, if data_root { Zone::Root } else { Zone::Pack }, 0);
    } else {
        result.skipped += 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn data_scope_excludes_unrelated_content() {
        assert_eq!(next(Zone::Root, "premium_cache"), None);
        assert_eq!(next(Zone::World, "db"), None);
        assert_eq!(next(Zone::World, "resource_packs"), Some(Zone::Pack));
        assert_eq!(
            next(Zone::Mojang, "development_resource_packs"),
            Some(Zone::Pack)
        );
        assert!(!safe_root(Path::new(r"\\server\share\packs")));
        assert!(!safe_root(Path::new(r"C:\")));
        assert!(!safe_root(Path::new("relative")));
    }

    #[test]
    fn counts_containers_without_opening_members() {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for name in [
            "packs/child.mcpack",
            "pack/content.zipe.bak",
            "pack/CONTENT.ZIPE",
            "content.zipe",
        ] {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
        }
        let mut report = Report::default();
        let path = Path::new("sample.mcpack");
        assert!(report.directory(path, writer.finish().unwrap()));
        assert_eq!(report.candidates, [path]);
        assert_eq!(report.skipped, 1);
    }

    #[test]
    fn limits_and_incomplete_input_are_not_reported_as_clean() {
        let mut report = Report::default();
        let path = Path::new("empty.zip");
        assert!(!report.directory(path, Cursor::new(Vec::new())));
        assert!(!report.archive(path, PER_ARCHIVE + 1));
        report.archive_bytes = TOTAL_ARCHIVES;
        assert!(!report.archive(path, 1));
        report.entries = MAX_ENTRIES;
        report.visit(path, Zone::Pack, 0);
        assert_eq!(report.skipped, 1);
    }
}
