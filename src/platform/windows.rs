use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::sync::Mutex;

use widestring::U16CString;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, BOOLEAN, ERROR_INVALID_DATA, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
    GENERIC_READ, GENERIC_WRITE, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FileBasicInfo, FileEndOfFileInfo, GetDiskFreeSpaceW, GetFileInformationByHandleEx,
    GetFileSizeEx, GetVolumeInformationW, GetVolumePathNameW, SetFileInformationByHandle,
    CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_SPARSE_FILE, FILE_BASIC_INFO,
    FILE_END_OF_FILE_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    DUPLICATE_EXTENTS_DATA, FILE_SET_SPARSE_BUFFER, FSCTL_DUPLICATE_EXTENTS_TO_FILE,
    FSCTL_GET_INTEGRITY_INFORMATION, FSCTL_GET_INTEGRITY_INFORMATION_BUFFER,
    FSCTL_SET_INTEGRITY_INFORMATION, FSCTL_SET_INTEGRITY_INFORMATION_BUFFER, FSCTL_SET_SPARSE,
};
use windows::Win32::System::SystemServices::FILE_SUPPORTS_BLOCK_REFCOUNTING;
use windows::Win32::System::IO::DeviceIoControl;

pub fn reflink_sync(src: &str, dest: &str) -> io::Result<()> {
    let source_file_handle = open_file(src).map_err(windows_error_to_io_error)?;
    let source_volume = get_volume_info_for_path(src).map_err(windows_error_to_io_error)?;

    if !source_volume.supports_cow {
        return Err(io::Error::other(
            "Source volume does not support copy-on-write",
        ));
    }

    let dest_volume_root = get_volume_root_for_path(dest).map_err(windows_error_to_io_error)?;
    if source_volume.volume_root != dest_volume_root {
        return Err(io::Error::other(
            "Source and destination must be on the same volume",
        ));
    }

    let dest_file_handle = create_file(dest).map_err(windows_error_to_io_error)?;

    let result = clone_file(&source_file_handle, &dest_file_handle, &source_volume);
    if let Err(error) = result {
        drop(dest_file_handle);
        let _ = std::fs::remove_file(dest);
        return Err(windows_error_to_io_error(error));
    }

    Ok(())
}

fn windows_error_to_io_error(error: windows::core::Error) -> io::Error {
    let raw_code = error.code().0 as u32;
    if raw_code & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((raw_code & 0x0000_FFFF) as i32)
    } else {
        io::Error::other(error)
    }
}

#[derive(Debug)]
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn as_raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn open_file(file_path: &str) -> Result<OwnedHandle, windows::core::Error> {
    let wide_file_path = U16CString::from_str(file_path).unwrap();

    unsafe {
        let file_handle = CreateFileW(
            PCWSTR(wide_file_path.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            HANDLE(0),
        )?;

        if file_handle.is_invalid() {
            Err(windows::core::Error::from_win32())
        } else {
            Ok(OwnedHandle(file_handle))
        }
    }
}

fn create_file(file_path: &str) -> Result<OwnedHandle, windows::core::Error> {
    let wide_file_path = U16CString::from_str(file_path).unwrap();

    unsafe {
        let file_handle = CreateFileW(
            PCWSTR(wide_file_path.as_ptr()),
            GENERIC_WRITE.0 | GENERIC_READ.0,
            FILE_SHARE_DELETE | FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            HANDLE(0),
        )?;

        if file_handle.is_invalid() {
            Err(windows::core::Error::from_win32())
        } else {
            Ok(OwnedHandle(file_handle))
        }
    }
}

fn clone_file(
    source_file_handle: &OwnedHandle,
    dest_file_handle: &OwnedHandle,
    source_volume: &VolumeInfo,
) -> Result<(), windows::core::Error> {
    let source_file_size = get_file_size(source_file_handle)?;
    if source_file_size == 0 {
        return set_file_size(dest_file_handle, 0);
    }

    let clone_len = round_up_to_cluster_boundary(
        source_file_size,
        source_volume.cluster_size.try_into().unwrap(),
    );

    set_file_size(dest_file_handle, clone_len)?;

    match duplicate_extents(
        dest_file_handle,
        source_file_handle,
        clone_len,
        source_volume.cluster_size,
    ) {
        Ok(()) => {}
        Err(error) if should_retry_with_compatibility(&error) => {
            apply_compatibility_attributes(source_file_handle, dest_file_handle)?;
            duplicate_extents(
                dest_file_handle,
                source_file_handle,
                clone_len,
                source_volume.cluster_size,
            )?;
        }
        Err(error) => return Err(error),
    }

    if clone_len != source_file_size {
        set_file_size(dest_file_handle, source_file_size)?;
    }

    Ok(())
}

fn should_retry_with_compatibility(error: &windows::core::Error) -> bool {
    let code = error.code().0 as u32;
    code == hresult_from_win32(ERROR_INVALID_PARAMETER.0)
        || code == hresult_from_win32(ERROR_INVALID_DATA.0)
        || code == hresult_from_win32(ERROR_NOT_SUPPORTED.0)
}

fn hresult_from_win32(error: u32) -> u32 {
    if error == 0 {
        0
    } else {
        (error & 0x0000_FFFF) | (7 << 16) | 0x8000_0000
    }
}

fn apply_compatibility_attributes(
    source_file_handle: &OwnedHandle,
    dest_file_handle: &OwnedHandle,
) -> Result<(), windows::core::Error> {
    if get_file_sparse_status(source_file_handle)? {
        set_sparse(dest_file_handle, true)?;
    }

    let integrity_info = get_integrity_info(source_file_handle)?;
    let _ = set_integrity_info(dest_file_handle, integrity_info);

    Ok(())
}

fn get_file_size(file_handle: &OwnedHandle) -> Result<u64, windows::core::Error> {
    let mut file_size = 0;

    unsafe {
        GetFileSizeEx(file_handle.as_raw(), &mut file_size)?;
    }

    Ok(file_size as u64)
}

fn get_file_sparse_status(file_handle: &OwnedHandle) -> Result<bool, windows::core::Error> {
    let mut info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };

    unsafe {
        GetFileInformationByHandleEx(
            file_handle.as_raw(),
            FileBasicInfo,
            &mut info as *mut _ as *mut c_void,
            size_of::<FILE_BASIC_INFO>().try_into().unwrap(),
        )?;
    }

    Ok(info.FileAttributes & FILE_ATTRIBUTE_SPARSE_FILE.0 != 0)
}

fn set_sparse(file_handle: &OwnedHandle, sparse: bool) -> Result<(), windows::core::Error> {
    let mut bytes_returned: u32 = 0;

    if sparse {
        unsafe {
            DeviceIoControl(
                file_handle.as_raw(),
                FSCTL_SET_SPARSE,
                None,
                0,
                None,
                0,
                Some(&mut bytes_returned),
                None,
            )
        }
    } else {
        let mut sparse_buffer = FILE_SET_SPARSE_BUFFER {
            SetSparse: BOOLEAN(0),
        };

        unsafe {
            DeviceIoControl(
                file_handle.as_raw(),
                FSCTL_SET_SPARSE,
                Some(&mut sparse_buffer as *mut _ as *const c_void),
                size_of::<FILE_SET_SPARSE_BUFFER>().try_into().unwrap(),
                None,
                0,
                Some(&mut bytes_returned),
                None,
            )
        }
    }
}

fn get_integrity_info(
    file_handle: &OwnedHandle,
) -> Result<FSCTL_GET_INTEGRITY_INFORMATION_BUFFER, windows::core::Error> {
    let mut integrity_info: MaybeUninit<FSCTL_GET_INTEGRITY_INFORMATION_BUFFER> =
        MaybeUninit::uninit();
    let mut bytes_returned: u32 = 0;

    unsafe {
        DeviceIoControl(
            file_handle.as_raw(),
            FSCTL_GET_INTEGRITY_INFORMATION,
            None,
            0,
            Some(integrity_info.as_mut_ptr() as *mut c_void),
            size_of::<FSCTL_GET_INTEGRITY_INFORMATION_BUFFER>()
                .try_into()
                .unwrap(),
            Some(&mut bytes_returned),
            None,
        )?;

        Ok(integrity_info.assume_init())
    }
}

fn set_integrity_info(
    file_handle: &OwnedHandle,
    integrity_info: FSCTL_GET_INTEGRITY_INFORMATION_BUFFER,
) -> Result<(), windows::core::Error> {
    let mut set_info = FSCTL_SET_INTEGRITY_INFORMATION_BUFFER {
        ChecksumAlgorithm: integrity_info.ChecksumAlgorithm,
        Reserved: integrity_info.Reserved,
        Flags: integrity_info.Flags,
    };
    let mut bytes_returned: u32 = 0;

    unsafe {
        DeviceIoControl(
            file_handle.as_raw(),
            FSCTL_SET_INTEGRITY_INFORMATION,
            Some(&mut set_info as *mut _ as *const c_void),
            size_of::<FSCTL_SET_INTEGRITY_INFORMATION_BUFFER>()
                .try_into()
                .unwrap(),
            None,
            0,
            Some(&mut bytes_returned),
            None,
        )
    }
}

fn set_file_size(file_handle: &OwnedHandle, file_size: u64) -> Result<(), windows::core::Error> {
    let mut eof_info = FILE_END_OF_FILE_INFO {
        EndOfFile: file_size.try_into().unwrap(),
    };

    unsafe {
        SetFileInformationByHandle(
            file_handle.as_raw(),
            FileEndOfFileInfo,
            &mut eof_info as *mut _ as *mut c_void,
            size_of::<FILE_END_OF_FILE_INFO>().try_into().unwrap(),
        )
    }
}

#[derive(Clone)]
struct VolumeInfo {
    supports_cow: bool,
    cluster_size: u64,
    volume_root: String,
}

impl VolumeInfo {
    fn new(supports_cow: bool, cluster_size: u64, volume_root: String) -> Self {
        Self {
            supports_cow,
            cluster_size,
            volume_root,
        }
    }
}

fn round_up_to_cluster_boundary(n: u64, cluster_size: i64) -> u64 {
    let n = n as i64;
    ((n + cluster_size - 1) & !(cluster_size - 1)) as u64
}

lazy_static::lazy_static! {
    static ref VOLUME_INFO_CACHE: Mutex<HashMap<String, VolumeInfo>> = Mutex::new(HashMap::new());
}

fn get_volume_info_for_path(path: &str) -> Result<VolumeInfo, windows::core::Error> {
    let volume_root = get_volume_root_for_path(path)?;

    {
        let cache = VOLUME_INFO_CACHE.lock().unwrap();
        if let Some(cached_info) = cache.get(&volume_root) {
            return Ok(cached_info.clone());
        }
    }

    let wide_path = U16CString::from_str(&volume_root).unwrap();

    let mut volume_name = vec![0u16; 260];
    let mut volume_serial_number: u32 = 0;
    let mut maximum_component_length: u32 = 0;
    let mut file_system_flags: u32 = 0;
    let mut file_system_name = vec![0u16; 260];

    unsafe {
        GetVolumeInformationW(
            PCWSTR(wide_path.as_ptr()),
            Some(&mut volume_name),
            Some(&mut volume_serial_number),
            Some(&mut maximum_component_length),
            Some(&mut file_system_flags),
            Some(&mut file_system_name),
        )?;
    }

    let supports_cow = (file_system_flags & FILE_SUPPORTS_BLOCK_REFCOUNTING) != 0;

    let mut sectors_per_cluster = 0;
    let mut bytes_per_sector = 0;
    let mut number_of_free_clusters = 0;
    let mut total_number_of_clusters = 0;

    unsafe {
        GetDiskFreeSpaceW(
            PCWSTR(wide_path.as_ptr()),
            Some(&mut sectors_per_cluster),
            Some(&mut bytes_per_sector),
            Some(&mut number_of_free_clusters),
            Some(&mut total_number_of_clusters),
        )?;
    }

    let cluster_size = sectors_per_cluster as u64 * bytes_per_sector as u64;
    let volume_info = VolumeInfo::new(supports_cow, cluster_size, volume_root.clone());

    {
        let mut cache = VOLUME_INFO_CACHE.lock().unwrap();
        cache.insert(volume_root, volume_info.clone());
    }

    Ok(volume_info)
}

fn get_volume_root_for_path(path: &str) -> Result<String, windows::core::Error> {
    if let Some(volume_root) = parse_volume_root(path) {
        return Ok(volume_root);
    }

    let wide_path = U16CString::from_str(path).unwrap();
    let mut volume_root = vec![0u16; 260];

    unsafe {
        GetVolumePathNameW(PCWSTR(wide_path.as_ptr()), &mut volume_root)?;
    }

    Ok(wide_buffer_to_string(&volume_root))
}

fn parse_volume_root(path: &str) -> Option<String> {
    let path = path.replace('/', "\\");
    let path = path.strip_prefix(r"\\?\").unwrap_or(&path);
    let path = path.strip_prefix(r"\\.\").unwrap_or(path);

    if path.len() >= 3 && path.as_bytes()[1] == b':' && path.as_bytes()[2] == b'\\' {
        let drive = path.chars().next()?.to_ascii_uppercase();
        return Some(format!("{drive}:\\"));
    }

    let unc = match path.strip_prefix(r"UNC\") {
        Some(unc) => unc,
        None => path.strip_prefix(r"\\")?,
    };
    let mut parts = unc.split('\\');
    let server = parts.next()?;
    let share = parts.next()?;

    if server.is_empty() || share.is_empty() {
        None
    } else {
        Some(format!(r"\\{server}\{share}\"))
    }
}

fn wide_buffer_to_string(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

fn duplicate_extents(
    dest_file_handle: &OwnedHandle,
    source_file_handle: &OwnedHandle,
    source_file_length: u64,
    cluster_size: u64,
) -> Result<(), windows::core::Error> {
    if cluster_size != 4096 && cluster_size != 65536 {
        return Err(windows::core::Error::new(
            windows::core::HRESULT(hresult_from_win32(ERROR_INVALID_PARAMETER.0) as i32),
            "Cluster size of source must either be 4K or 64K (restricted by ReFS)".into(),
        ));
    }

    let max_chunk_size = max_duplicate_extents_chunk_size(cluster_size);
    let mut source_offset = 0;

    while source_offset < source_file_length {
        let this_chunk_size = std::cmp::min(source_file_length - source_offset, max_chunk_size);

        let mut duplicate_extents_data = DUPLICATE_EXTENTS_DATA {
            FileHandle: source_file_handle.as_raw(),
            SourceFileOffset: source_offset.try_into().unwrap(),
            TargetFileOffset: source_offset.try_into().unwrap(),
            ByteCount: this_chunk_size.try_into().unwrap(),
        };

        unsafe {
            DeviceIoControl(
                dest_file_handle.as_raw(),
                FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                Some(&mut duplicate_extents_data as *mut _ as *const c_void),
                size_of::<DUPLICATE_EXTENTS_DATA>().try_into().unwrap(),
                None,
                0,
                None,
                None,
            )?;
        }

        source_offset += this_chunk_size;
    }

    Ok(())
}

fn max_duplicate_extents_chunk_size(cluster_size: u64) -> u64 {
    const FOUR_GIB: u64 = 4 * 1024 * 1024 * 1024;
    (FOUR_GIB - 1) & !(cluster_size - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use tempfile::{self, Builder};

    fn create_test_file(path: &std::path::Path, content: &[u8]) {
        let mut file = std::fs::File::create(path).unwrap();
        file.write_all(content).unwrap();
    }

    fn read_file(path: &std::path::Path) -> Vec<u8> {
        let mut file = std::fs::File::open(path).unwrap();
        let mut content = Vec::new();
        file.read_to_end(&mut content).unwrap();
        content
    }

    #[test]
    fn should_open_file() {
        let file_path = "C:\\Windows\\System32\\notepad.exe";
        let file_handle = open_file(file_path);
        assert!(file_handle.is_ok());
    }

    #[test]
    fn should_fail_to_open_nonexistent_file() {
        let file_path = "C:\\Windows\\System32\\nonexistent.exe";
        let file_handle = open_file(file_path);
        assert!(file_handle.is_err());
    }

    #[test]
    fn should_create_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test.txt");

        let file_handle = create_file(file_path.to_str().unwrap()).unwrap();
        drop(file_handle);

        let file_handle = open_file(file_path.to_str().unwrap()).unwrap();
        drop(file_handle);

        temp_dir.close().unwrap();
    }

    #[test]
    fn should_fail_to_create_existing_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test.txt");

        let file_handle = create_file(file_path.to_str().unwrap()).unwrap();
        drop(file_handle);

        let file_handle = create_file(file_path.to_str().unwrap());
        assert!(file_handle.is_err());

        temp_dir.close().unwrap();
    }

    #[test]
    fn should_get_file_size() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test.txt");
        let data = "Hello, world!";

        create_test_file(&file_path, data.as_bytes());

        let file_handle = open_file(file_path.to_str().unwrap()).unwrap();
        let file_size = get_file_size(&file_handle).unwrap();
        drop(file_handle);

        assert_eq!(file_size, data.len() as u64);

        temp_dir.close().unwrap();
    }

    #[test]
    fn should_close_handle_when_dropped() {
        let file_path = "C:\\Windows\\System32\\notepad.exe";
        let file_handle = open_file(file_path).unwrap();
        drop(file_handle);
    }

    #[test]
    fn should_get_current_volume_info() {
        let current_dir = std::env::current_dir().unwrap();
        let current_dir_str = current_dir.to_str().unwrap();

        let volume_info = get_volume_info_for_path(current_dir_str).unwrap();

        assert!(volume_info.supports_cow);
        assert!(volume_info.cluster_size > 0);
    }

    #[test]
    fn should_get_volume_info_for_path() {
        let file_path = "C:\\Windows\\System32\\notepad.exe";
        let volume_info = get_volume_info_for_path(file_path).unwrap();

        assert!(!volume_info.supports_cow);
        assert!(volume_info.cluster_size > 0);
    }

    #[test]
    fn should_get_file_sparse_status() {
        let file_path = "C:\\Windows\\System32\\notepad.exe";
        let file_handle = open_file(file_path).unwrap();
        let sparse_status = get_file_sparse_status(&file_handle).unwrap();
        drop(file_handle);
        assert!(!sparse_status);
    }

    #[test]
    fn should_parse_common_volume_roots_without_syscall() {
        assert_eq!(
            parse_volume_root(r"e:\code\file.txt").unwrap(),
            String::from(r"E:\")
        );
        assert_eq!(
            parse_volume_root(r"\\?\E:\code\file.txt").unwrap(),
            String::from(r"E:\")
        );
        assert_eq!(
            parse_volume_root(r"\\server\share\dir\file.txt").unwrap(),
            String::from(r"\\server\share\")
        );
        assert_eq!(
            parse_volume_root(r"\\?\UNC\server\share\dir\file.txt").unwrap(),
            String::from(r"\\server\share\")
        );
    }

    #[test]
    fn should_reflink_empty_file() {
        let temp_dir = Builder::new()
            .prefix("cow_empty")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        let src = temp_dir.path().join("src.dat");
        let dest = temp_dir.path().join("dest.dat");

        create_test_file(&src, b"");
        reflink_sync(src.to_str().unwrap(), dest.to_str().unwrap()).unwrap();

        assert_eq!(std::fs::metadata(dest).unwrap().len(), 0);
    }

    #[test]
    fn should_reflink_file_smaller_than_cluster() {
        let temp_dir = Builder::new()
            .prefix("cow_small")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        let src = temp_dir.path().join("src.dat");
        let dest = temp_dir.path().join("dest.dat");
        let content = b"small refs clone";

        create_test_file(&src, content);
        reflink_sync(src.to_str().unwrap(), dest.to_str().unwrap()).unwrap();

        assert_eq!(read_file(&dest), content);
    }

    #[test]
    fn should_reflink_file_that_is_not_cluster_aligned() {
        let temp_dir = Builder::new()
            .prefix("cow_unaligned")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        let src = temp_dir.path().join("src.dat");
        let dest = temp_dir.path().join("dest.dat");
        let volume_info = get_volume_info_for_path(src.to_str().unwrap()).unwrap();
        let content = vec![42u8; volume_info.cluster_size as usize + 37];

        create_test_file(&src, &content);
        reflink_sync(src.to_str().unwrap(), dest.to_str().unwrap()).unwrap();

        assert_eq!(
            std::fs::metadata(&dest).unwrap().len(),
            content.len() as u64
        );
        assert_eq!(read_file(&dest), content);
    }

    #[test]
    fn should_fail_if_destination_already_exists() {
        let temp_dir = Builder::new()
            .prefix("cow_existing")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        let src = temp_dir.path().join("src.dat");
        let dest = temp_dir.path().join("dest.dat");

        create_test_file(&src, b"source");
        create_test_file(&dest, b"dest");

        let error = reflink_sync(src.to_str().unwrap(), dest.to_str().unwrap()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn should_fail_for_different_volumes_when_available() {
        let source_dir = Builder::new()
            .prefix("cow_cross_volume_src")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        let dest_dir = tempfile::tempdir().unwrap();

        let src = source_dir.path().join("src.dat");
        let dest = dest_dir.path().join("dest.dat");
        let src_volume = get_volume_info_for_path(src.to_str().unwrap()).unwrap();
        let dest_volume = get_volume_info_for_path(dest.to_str().unwrap()).unwrap();

        if src_volume.volume_root == dest_volume.volume_root {
            return;
        }

        create_test_file(&src, b"cross volume");
        let error = reflink_sync(src.to_str().unwrap(), dest.to_str().unwrap()).unwrap_err();
        assert!(error.to_string().contains("same volume"));
    }

    #[test]
    fn should_reflink_sparse_source_file() {
        let temp_dir = Builder::new()
            .prefix("cow_sparse")
            .tempdir_in(std::env::current_dir().unwrap())
            .unwrap();
        let src = temp_dir.path().join("src.dat");
        let dest = temp_dir.path().join("dest.dat");

        let src_handle = create_file(src.to_str().unwrap()).unwrap();
        if set_sparse(&src_handle, true).is_err() {
            return;
        }
        set_file_size(&src_handle, 128 * 1024).unwrap();
        drop(src_handle);

        reflink_sync(src.to_str().unwrap(), dest.to_str().unwrap()).unwrap();

        assert_eq!(std::fs::metadata(&dest).unwrap().len(), 128 * 1024);
        let dest_handle = open_file(dest.to_str().unwrap()).unwrap();
        assert!(get_file_sparse_status(&dest_handle).unwrap());
    }
}
