//! Native generation tokens are optional. Missing or unsupported volume features
//! select the portable, whole-file BLAKE3 verification path.

#[cfg(unix)]
pub(super) fn identity(metadata: &std::fs::Metadata) -> (u64, u64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (
        metadata.dev(),
        metadata.ino(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

#[cfg(windows)]
pub(super) fn read(file: &std::fs::File, _: &std::path::Path) -> Option<blake3::Hash> {
    use std::{
        fs::OpenOptions,
        mem::{offset_of, size_of},
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
        ptr,
    };
    use windows_sys::Win32::{
        Storage::FileSystem::{
            FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
            FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, VOLUME_NAME_GUID,
        },
        System::{
            Ioctl::{
                FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_FILE_USN_DATA, USN_RECORD_V2, USN_RECORD_V3,
            },
            IO::DeviceIoControl,
        },
    };

    let handle = file.as_raw_handle();
    let mut id = FILE_ID_INFO::default();
    let mut info = FILE_BASIC_INFO::default();
    let mut path = vec![0u16; 32_768];
    // SAFETY: the live file handle and the two buffers match their information classes.
    let len = unsafe {
        if GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            ptr::from_mut(&mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        ) == 0
            || GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                ptr::from_mut(&mut info).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
        {
            return None;
        }
        GetFinalPathNameByHandleW(
            handle,
            path.as_mut_ptr(),
            path.len() as u32,
            VOLUME_NAME_GUID,
        )
    } as usize;
    // Use the volume of this handle, including files reached via a mounted directory.
    let path = String::from_utf16(path.get(..len)?).ok()?;
    let root_end = path.find("}\\")? + 2;
    // A directory handle to the root permits a metadata-only query without
    // requesting raw volume read access. An unavailable journal is a cache miss.
    let volume = OpenOptions::new()
        .access_mode(0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&path[..root_end])
        .ok()?;

    let mut journal = [0u8; 128];
    let mut record = [0u8; 1024];
    let mut returned = 0;
    // SAFETY: both synchronous calls receive writable buffers with their actual
    // lengths. We read only initialized fields within the returned byte count.
    unsafe {
        if DeviceIoControl(
            volume.as_raw_handle(),
            FSCTL_QUERY_USN_JOURNAL,
            ptr::null(),
            0,
            journal.as_mut_ptr().cast(),
            journal.len() as u32,
            &mut returned,
            ptr::null_mut(),
        ) == 0
            || returned < 8
        {
            return None;
        }
        if DeviceIoControl(
            handle,
            FSCTL_READ_FILE_USN_DATA,
            ptr::null(),
            0,
            record.as_mut_ptr().cast(),
            record.len() as u32,
            &mut returned,
            ptr::null_mut(),
        ) == 0
            || returned < 8
        {
            return None;
        }
    }
    let offset = match u16::from_le_bytes([record[4], record[5]]) {
        2 => offset_of!(USN_RECORD_V2, Usn),
        3 => offset_of!(USN_RECORD_V3, Usn),
        _ => return None,
    };
    let usn = record.get(..returned as usize)?.get(offset..offset + 8)?;
    if usn == [0; 8] || journal[..8] == [0; 8] {
        return None;
    }
    let mut hash = blake3::Hasher::new();
    hash.update(&id.VolumeSerialNumber.to_le_bytes());
    hash.update(&id.FileId.Identifier);
    hash.update(&info.ChangeTime.to_le_bytes());
    hash.update(&journal[..8]);
    hash.update(usn);
    Some(hash.finalize())
}

#[cfg(target_os = "macos")]
pub(super) fn read(file: &std::fs::File, path: &std::path::Path) -> Option<blake3::Hash> {
    use objc2::rc::autoreleasepool;
    use objc2_foundation::{
        NSKeyedArchiver, NSURLGenerationIdentifierKey, NSURLVolumeUUIDStringKey, NSURL,
    };
    use std::os::unix::fs::MetadataExt;

    autoreleasepool(|_| {
        let url = NSURL::from_file_path(path)?;
        let mut hash = blake3::Hasher::new();
        let metadata = file.metadata().ok()?;
        hash.update(&metadata.ino().to_le_bytes());
        hash.update(&metadata.ctime().to_le_bytes());
        hash.update(&metadata.ctime_nsec().to_le_bytes());
        // SAFETY: Foundation supplies both read-only keys. Their documented
        // values support secure coding. No archive from disk is deserialized.
        unsafe {
            for key in [NSURLVolumeUUIDStringKey, NSURLGenerationIdentifierKey] {
                let mut value = None;
                url.getResourceValue_forKey_error(&mut value, key).ok()?;
                let data = NSKeyedArchiver::archivedDataWithRootObject_requiringSecureCoding_error(
                    value.as_deref()?,
                    true,
                )
                .ok()?;
                hash.update(&data.to_vec());
            }
        }
        Some(hash.finalize())
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) fn read(_: &std::fs::File, _: &std::path::Path) -> Option<blake3::Hash> {
    None
}
