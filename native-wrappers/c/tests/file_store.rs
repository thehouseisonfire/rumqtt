use rumqttc::*;
use std::ptr;
fn error_drop(error: &mut *mut rumqttc_error) {
    unsafe { rumqttc_error_destroy(*error) };
    *error = ptr::null_mut();
}
#[test]
fn disabled_feature_has_initialized_outputs_and_stable_exports() {
    if cfg!(feature = "file-session-store") {
        return;
    }
    unsafe {
        let mut out = ptr::dangling_mut();
        let mut error = ptr::null_mut();
        assert_eq!(
            rumqttc_file_store_context_new(ptr::null(), &raw mut out, &raw mut error),
            3
        );
        assert!(out.is_null());
        error_drop(&mut error);
        let mut state = 999;
        assert_eq!(
            rumqttc_file_store_operation_poll(ptr::null(), &raw mut state, &raw mut error),
            3
        );
        assert_eq!(state, 0);
        error_drop(&mut error);
        let mut key = rumqttc_bytes_view_t {
            data: ptr::dangling(),
            len: 1,
        };
        let mut filename = rumqttc_string_view_t {
            data: ptr::dangling(),
            len: 1,
        };
        assert_eq!(
            rumqttc_file_store_operation_key(
                ptr::null(),
                &raw mut key,
                &raw mut filename,
                &raw mut error
            ),
            3
        );
        assert!(key.data.is_null() && filename.data.is_null());
        assert_eq!((key.len, filename.len), (0, 0));
        error_drop(&mut error);
        assert_eq!(rumqttc_library_capabilities() & (1 << 22), 0);
    }
}
#[cfg(feature = "file-session-store")]
fn wait(op: *const rumqttc_file_store_operation) {
    unsafe {
        let mut state = 0;
        let mut error = ptr::null_mut();
        let status =
            rumqttc_file_store_operation_wait_timeout_ms(op, 5000, &raw mut state, &raw mut error);
        error_drop(&mut error);
        assert_eq!(status, 0);
        assert_eq!(state, 2);
    }
}
#[cfg(feature = "file-session-store")]
#[test]
fn retained_operations_and_duplicate_opens_preserve_typed_results() {
    // Golden values from the maintained adapter's v4 and v5 fixtures.
    check_store(
        1,
        b"\x01\x04\0\0\0\x05scope\0\0\0\x06client",
        "411b1d64b8f554f204d7fdf4578ac7fe7b3b550f157be36f4bf5816ff77bb46e.session",
    );
    check_store(
        2,
        b"\x01\x05\0\0\0\x05scope\0\0\0\x06client",
        "0d9d0d150464f826fe9632a8ecd5520e381e3b04490afb307e47da3da7f6c198.session",
    );
}

#[cfg(feature = "file-session-store")]
fn path_bytes(path: &std::path::Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_ne_bytes)
            .collect()
    }
}

#[cfg(feature = "file-session-store")]
fn check_store(protocol: u32, expected_key: &[u8], expected_filename: &str) {
    unsafe {
        let root = tempfile::tempdir().unwrap();
        #[cfg(target_os = "linux")]
        let root_path = {
            use std::os::unix::ffi::OsStrExt;
            let path = root
                .path()
                .join(std::ffi::OsStr::from_bytes(b"native-path-\xff"));
            std::fs::create_dir(&path).unwrap();
            path
        };
        #[cfg(not(target_os = "linux"))]
        let root_path = root.path().to_owned();
        let root_bytes = path_bytes(&root_path);
        let path = rumqttc_path_view_t {
            data: root_bytes.as_ptr().cast(),
            len: root_bytes.len() / if cfg!(windows) { 2 } else { 1 },
            encoding: if cfg!(windows) { 2 } else { 1 },
            reserved: 0,
        };
        let mut context = ptr::null_mut();
        let mut op = ptr::null_mut();
        let mut store = ptr::null_mut();
        let mut error = ptr::null_mut();
        assert_eq!(
            rumqttc_file_store_context_new(ptr::null(), &raw mut context, &raw mut error),
            0
        );
        assert_eq!(
            rumqttc_file_store_begin_open(
                context,
                protocol,
                path,
                ptr::null(),
                &raw mut op,
                &raw mut error
            ),
            0
        );
        wait(op);
        assert_eq!(
            rumqttc_file_store_operation_get_store(op, &raw mut store, &raw mut error),
            0
        );
        rumqttc_file_store_operation_release(op);
        assert_eq!(
            rumqttc_file_store_begin_open(
                context,
                protocol,
                path,
                ptr::null(),
                &raw mut op,
                &raw mut error
            ),
            0
        );
        let mut state = 0;
        assert_eq!(
            rumqttc_file_store_operation_wait_timeout_ms(op, 5000, &raw mut state, &raw mut error),
            2
        );
        assert_eq!(state, 3);
        let mut evidence: rumqttc_file_store_error_details_t = std::mem::zeroed();
        evidence.struct_size = std::mem::size_of_val(&evidence).try_into().unwrap();
        assert_eq!(
            rumqttc_error_file_store_details(error, &raw mut evidence),
            0
        );
        assert_eq!(evidence.kind, 2);
        error_drop(&mut error);
        rumqttc_file_store_operation_release(op);
        let scope = rumqttc_string_view_t {
            data: b"scope".as_ptr().cast(),
            len: 5,
        };
        let id = rumqttc_string_view_t {
            data: b"client".as_ptr().cast(),
            len: 6,
        };
        assert_eq!(
            rumqttc_file_store_inspect(store, scope, id, &raw mut op, &raw mut error),
            0
        );
        wait(op);
        let mut result: rumqttc_file_store_result_t = std::mem::zeroed();
        result.struct_size = std::mem::size_of_val(&result).try_into().unwrap();
        assert_eq!(
            rumqttc_file_store_operation_result(op, &raw mut result, &raw mut error),
            0
        );
        assert_eq!(result.kind, 1);
        assert_eq!(result.present, 0);
        let mut inspection = ptr::null_mut();
        assert_eq!(
            rumqttc_file_store_operation_retain(op, &raw mut inspection, &raw mut error),
            0
        );
        let mut key: rumqttc_bytes_view_t = std::mem::zeroed();
        let mut filename: rumqttc_string_view_t = std::mem::zeroed();
        assert_ne!(
            rumqttc_file_store_operation_key(op, &raw mut key, ptr::null_mut(), &raw mut error),
            0
        );
        assert!(key.data.is_null() && key.len == 0);
        error_drop(&mut error);
        assert_eq!(
            rumqttc_file_store_operation_key(op, &raw mut key, &raw mut filename, &raw mut error),
            0
        );
        rumqttc_file_store_operation_release(op);
        assert_eq!(
            rumqttc_file_store_close(store, &raw mut op, &raw mut error),
            0
        );
        wait(op);
        assert_eq!(
            rumqttc_file_store_context_request_shutdown(context, &raw mut error),
            0
        );
        assert_eq!(
            rumqttc_file_store_context_join_timeout_ms(context, 5000, &raw mut error),
            0
        );
        // Terminal observers remain readable after context quiescence.
        wait(op);
        rumqttc_file_store_operation_release(op);
        rumqttc_file_store_release(store);
        rumqttc_file_store_context_release(context);
        // Views borrowed before close survive through the retained inspection.
        assert_eq!(std::slice::from_raw_parts(key.data, key.len), expected_key);
        assert_eq!(
            std::slice::from_raw_parts(filename.data.cast::<u8>(), filename.len),
            expected_filename.as_bytes()
        );
        let expected_path = root_path
            .canonicalize()
            .unwrap()
            .join(if protocol == 1 { "v4" } else { "v5" })
            .join(expected_filename);
        assert!(!expected_path.exists());
        let expected_bytes = path_bytes(&expected_path);
        let mut length = 0;
        let mut encoding = 0;
        let copy = |buffer, capacity, length: &mut usize, encoding: &mut u32| {
            rumqttc_file_store_operation_path_copy(
                inspection,
                buffer,
                capacity,
                length,
                encoding,
                ptr::null_mut(),
            )
        };
        assert_eq!(copy(ptr::null_mut(), 0, &mut length, &mut encoding), 0);
        assert_eq!((length, encoding), (expected_bytes.len(), path.encoding));
        let mut bytes = vec![0xff; length];
        assert_ne!(
            copy(bytes.as_mut_ptr(), length - 1, &mut length, &mut encoding),
            0
        );
        assert!(bytes.iter().all(|&b| b == 0xff));
        assert_eq!(
            copy(bytes.as_mut_ptr(), bytes.len(), &mut length, &mut encoding),
            0
        );
        assert_eq!(bytes, expected_bytes);
        rumqttc_file_store_operation_release(inspection);
    }
}
