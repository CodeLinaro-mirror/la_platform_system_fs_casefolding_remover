/*
 * Copyright (C) 2025 The Android Open Source Project
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! A Rust program to remove casefolding from /data/media.
//!
//! This tool assumes that the init sequence has created an empty directory
//! called /data/media_temp.
//! It start by checking to see if the casefolding on /data/media matches that
//! requested by the appropriate properties.
//! If they do not match, it sets the correct casefolding flag on /data/media_temp,
//! moves the original /data/media to /data/media_temp/(un)casefolded,
//! then renames /data/media_temp to /data/media.
//! Finally it starts a service that can move a folder from the (un)casefolded
//! tree to /data/media.
//! This allows vold to move the folders over when their encryption keys are installed

use android_os_casefoldingremover::aidl::android::os::casefoldingremover::ICasefoldingRemover::{
    BnCasefoldingRemover, ICasefoldingRemover,
};
use binder::{BinderFeatures, Interface};
use log::{error, info};
use rustix::fd::AsRawFd;
use rustix::fs::{
    chmod, chown, getxattr, open, setxattr, stat, Gid, Mode, OFlags, Uid, XattrFlags,
};
use rustutils::android::system_properties;
use std::{fs, io, path::Path};

const FS_IOC_GETFLAGS: libc::c_int = 0x80086601u32 as i32;
const FS_IOC_SETFLAGS: libc::c_int = 0x40086602u32 as i32;
const FS_CASEFOLD_FL: u64 = 0x40000000;

const ADJUSTED_PROP: &str = "ro.casefolding.adjusted";
const STATUS_PROP: &str = "persist.sys.casefolding.status";
const ORIGINAL_FOLDER_PROP: &str = "ro.casefolding.original_folder";
const ENABLED_PROP: &str = "external_storage.casefold.enabled";
const OVERRIDE_PROP: &str = "persist.sys.casefold.enabled.override";

/// Main function. Calls to function to actually do the work, handles errors,
/// sets a property to trigger init to continue and conditionally starts the service
fn main() {
    android_logger::init_once(
        android_logger::Config::default()
            .with_tag("casefolding_remover")
            .with_max_level(log::LevelFilter::Trace),
    );

    // Try to set up new folders if needed
    let adjusted = match adjust_casefolding() {
        Ok(adjusted) => adjusted,
        Err(e) => {
            error!("Error moving data/media: {}", e);
            false
        }
    };

    // Success or no, must set property to allow init to continue
    let _ = write_prop(ADJUSTED_PROP, "1");

    // start_service() does not return, so must be last thing we do
    if adjusted {
        start_service();
    }
}

/// See if casefolding on /data/media matches properties. If not:
///      Create /data/media/temp
///      Move to /data/media_temp
///      Set casefolding on /data/media_temp correctly
///      Move /data/media to /data/media_temp/(un)casefolded
///      Move /data_media_temp to /data/media
///      Set ORIGINAL_FOLDER_PROP to /data/media/(un)casefolded
/// return true if folders will need moved from /data/media/(un)casefolded
///
/// This dance ensures /data/media has correct selinux labels and owner/group,
/// the desired casefold flag, and we have the original data in the folder
/// pointed to by ORIGINAL_FOLDER_PROP to be moved over when the decryption
/// key becomes available.
fn adjust_casefolding() -> io::Result<bool> {
    let media = Path::new("/data/media");
    let media_temp = Path::new("/data/media_temp");
    let temp = Path::new("temp");
    let casefolded = Path::new("casefolded");
    let uncasefolded = Path::new("uncasefolded");

    // Are we already in a partially enabled/disabled state? If so, just start the service
    if let Ok(value) = read_prop(STATUS_PROP) {
        match value.as_str() {
            "Enabling" => {
                write_prop(ORIGINAL_FOLDER_PROP, &media.join(uncasefolded).display().to_string())?;
                return Ok(true);
            }
            "Disabling" => {
                write_prop(ORIGINAL_FOLDER_PROP, &media.join(casefolded).display().to_string())?;
                return Ok(true);
            }
            _ => (),
        }
    };

    // Read build property
    let mut enabled = match system_properties::read_bool(ENABLED_PROP, false) {
        Ok(value) => value,
        Err(e) => return Err(io::Error::other(e.to_string())),
    };
    info!("Casefolding is {} from build", enabled);

    // Check override property
    match system_properties::read_bool(OVERRIDE_PROP, enabled) {
        Ok(value) => {
            if value != enabled {
                enabled = value;
                info!("Casefolding is {} from override", enabled);
            }
        }
        Err(e) => return Err(io::Error::other(e.to_string())),
    };

    if !media.exists() || !media.is_dir() {
        return Err(io::Error::other(format!("Directory '{}' does not exist.", media.display())));
    }

    // See if /data/media has correct casefolding already
    match get_casefolded(media) {
        Ok(value) => {
            info!("Casefolding is {} from {}", value, media.display());
            if value == enabled {
                info!("Nothing to do");
                return Ok(false);
            }
        }
        Err(e) => {
            return Err(io::Error::other(format!(
                "Error getting case folded flag '{}': {}",
                media.display(),
                e
            )));
        }
    }

    // See if we can just enable casefolding on empty folder?
    if set_casefolded(media, enabled).is_ok() {
        info!("Set casefolding on empty directory - done");
        return Ok(false);
    }

    // Create /data/media/temp, move to /data/media_temp, set casefold flag
    fs::create_dir(media.join(temp))?;
    copy_directory_metadata(media, &media.join(temp))?;
    fs::rename(media.join(temp), media_temp)?;
    set_casefolded(media_temp, enabled)?;

    let leaf = match enabled {
        true => uncasefolded,
        false => casefolded,
    };

    // Set property to final name of original /data/media,
    // being /data/media/(un)casefolded
    write_prop(ORIGINAL_FOLDER_PROP, &media.join(leaf).display().to_string())?;

    write_prop(
        STATUS_PROP,
        match enabled {
            true => "Enabling",
            false => "Disabling",
        },
    )?;

    // Put original folder into /data/media_temp/(un)casefolded then rename
    // /data/media_temp to /data/media. Note that if the first succeeds but
    // the second fails, the device will not boot. Do not put anything between
    // these lines. Also these should be the last actions we take
    fs::rename(media, media_temp.join(leaf))?;
    fs::rename(media_temp, media)?;

    Ok(true)
}

/// Get case folded flag from a folder
fn get_casefolded(file: &Path) -> io::Result<bool> {
    let file = open(file, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
    // SAFETY: Passing valid pointers and values.
    unsafe {
        let mut flags: u64 = 0;
        if libc::ioctl(file.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags) < 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(flags & FS_CASEFOLD_FL != 0)
    }
}

/// Set case folded flag on a folder
fn set_casefolded(file: &Path, enable: bool) -> io::Result<()> {
    let file = open(file, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
    // SAFETY: Passing valid pointers and values.
    unsafe {
        let mut flags: u64 = 0;
        if libc::ioctl(file.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags) < 0 {
            return Err(std::io::Error::last_os_error());
        }
        match enable {
            true => flags |= FS_CASEFOLD_FL,
            false => flags &= !FS_CASEFOLD_FL,
        }
        if libc::ioctl(file.as_raw_fd(), FS_IOC_SETFLAGS, &mut flags) < 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(())
    }
}

/// Start the service
fn start_service() {
    let my_service = MyService;
    let my_service_binder = BnCasefoldingRemover::new_binder(my_service, BinderFeatures::default());
    binder::add_service("android.os.casefoldingremover", my_service_binder.as_binder())
        .expect("Failed to register service?");

    // Does not return - spawn or perform any work you mean to do before this call.
    binder::ProcessState::join_thread_pool()
}

struct MyService;

impl Interface for MyService {}

impl ICasefoldingRemover for MyService {
    fn moveFolder(&self, source: &str, dest: &str) -> binder::Result<()> {
        match move_folder(Path::new(source), Path::new(dest)) {
            Ok(()) => Ok(()),
            Err(e) => {
                error!("Failed to remove case {}", e);
                Ok(())
            }
        }
    }
}

/// Uses recursive linking to move a source directory to a target directory, and deletes the source on success
///
/// # Arguments
/// * `source` - A reference to the source Path.
/// * `dest` - A reference to the destination Path.
fn move_folder(source: &Path, dest: &Path) -> io::Result<()> {
    info!("Moving from {} to {}", source.display(), dest.display());
    let original_folder = read_prop(ORIGINAL_FOLDER_PROP)?;
    let original_path = Path::new(&original_folder);
    let destination_path = original_path
        .parent()
        .ok_or(io::Error::other(format!("Can't get parent from {}", original_path.display())))?;

    if !source.starts_with(original_path) {
        return Err(io::Error::other(format!(
            "source {} does not start with {}",
            source.display(),
            original_path.display()
        )));
    }

    if !dest.starts_with(destination_path) {
        return Err(io::Error::other(format!(
            "source {} does not start with {}",
            dest.display(),
            destination_path.display()
        )));
    }

    if !source.exists() {
        return Ok(());
    }

    let enabled = read_prop(STATUS_PROP)? == "Enabling";

    match link_recursively(source, dest) {
        Ok(()) => (),
        Err(e) => {
            error! {"Recursively linking folder {} failed with error {}", source.display(), e};
            info! {"Attempting to move folder to dest (does not change casefolding)"};

            // Record failed first
            let _ = write_prop(
                STATUS_PROP,
                match enabled {
                    true => "Enabling failed",
                    false => "Disabling failed",
                },
            );

            // Now attempt to move folder. It will be incorrectly casefolded, but at
            // least we shouldn't lose any data
            let _ = fs::remove_dir_all(dest);
            fs::rename(source, dest)?;
            return Ok(());
        }
    }

    // Remove the source folder and attempt to clean out the entire source tree if empty
    fs::remove_dir_all(source)?;
    let mut parent = source;
    loop {
        parent = parent
            .parent()
            .ok_or(io::Error::other(format!("Failed to get parent of {}", source.display())))?;
        if parent.read_dir()?.next().is_none() {
            fs::remove_dir(parent)?;
            if parent == original_path {
                write_prop(
                    STATUS_PROP,
                    match enabled {
                        true => "Enabled",
                        false => "Disabled",
                    },
                )?;
                return Ok(());
            }
        } else {
            return Ok(());
        }
    }
}

/// Recursively traverses the source directory and creates corresponding hard links in the destination directory.
///
/// # Arguments
/// * `source` - A reference to the source Path.
/// * `dest` - A reference to the destination Path.
fn link_recursively(source: &Path, dest: &Path) -> io::Result<()> {
    // Create the destination directory if it doesn't already exist.
    // `create_dir_all` is used to create all parent directories as needed.
    fs::create_dir_all(dest)?;
    copy_directory_metadata(source, dest)?;

    // Read the contents of the source directory.
    let entries = fs::read_dir(source)?;

    // Iterate through each entry (file or directory) in the source directory.
    for entry in entries {
        // Unwrap the entry or propagate the error.
        let entry = entry?;
        let entry_path = entry.path();
        let file_name = match entry_path.file_name() {
            Some(name) => name,
            None => {
                return Err(io::Error::other(format!(
                    "Could not get file name from {}",
                    entry_path.display()
                )))
            }
        };

        // Construct the full path for the corresponding hard link or directory in the destination.
        let dest_path = dest.join(file_name);

        let metadata = fs::symlink_metadata(&entry_path)?;
        if metadata.is_dir() {
            link_recursively(&entry_path, &dest_path)?;
        } else if metadata.is_file() || metadata.is_symlink() {
            // Move symlinks, since the target file will end up in exactly the same place it started.
            fs::hard_link(&entry_path, &dest_path)?;
        } else {
            return Err(io::Error::other(format!(
                "Unknown file type for {}",
                entry_path.display()
            )));
        }
    }

    // Return an empty `Ok` to indicate success.
    Ok(())
}

/// Copies the owner, group, and permissions from a source directory to a destination directory.
///
/// # Arguments
/// * `source_path` - The path to the source directory.
/// * `destination_path` - The path to the destination directory.
fn copy_directory_metadata(source_path: &Path, destination_path: &Path) -> io::Result<()> {
    const SELINUX_LABEL: &str = "security.selinux";
    let mut attr: Vec<u8> = Vec::new();
    let size = getxattr(source_path, SELINUX_LABEL, &mut attr).map_err(|e| {
        io::Error::other(format!(
            "Error getting size of selinux label from {}: {}",
            source_path.display(),
            e
        ))
    })?;
    attr.resize(size, 0u8);
    getxattr(source_path, SELINUX_LABEL, &mut attr).map_err(|e| {
        io::Error::other(format!(
            "Error reading selinux label from {}: {}",
            source_path.display(),
            e
        ))
    })?;
    setxattr(destination_path, SELINUX_LABEL, &attr, XattrFlags::empty()).map_err(|e| {
        io::Error::other(format!(
            "Error writing selinux label {} to {}: {}",
            String::from_utf8_lossy(&attr),
            destination_path.display(),
            e
        ))
    })?;

    let source_stat = stat(source_path)?;
    chmod(destination_path, Mode::from_raw_mode(source_stat.st_mode))?;
    chown(
        destination_path,
        Some(Uid::from_raw(source_stat.st_uid)),
        Some(Gid::from_raw(source_stat.st_gid)),
    )?;
    Ok(())
}

/// Read property
fn read_prop(name: &str) -> io::Result<String> {
    let wrapped_value = system_properties::read(name)
        .map_err(|e| io::Error::other(format!("Error reading property {}: {}", name, e)))?;
    match wrapped_value {
        Some(value) => Ok(value),
        None => Err(io::Error::from(io::ErrorKind::NotFound)),
    }
}

/// Write property
fn write_prop(name: &str, value: &str) -> io::Result<()> {
    system_properties::write(name, value).map_err(|e| {
        io::Error::other(format!("Error writing value {} to property {}: {}", value, name, e))
    })?;
    Ok(())
}
