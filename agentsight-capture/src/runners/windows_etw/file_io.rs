// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

//! Schema-driven decoder, NT-device path translator, and IRP correlator for
//! classic Windows ETW `FileIo` kernel events.

use std::collections::{HashMap, VecDeque};
use windows_sys::Win32::Storage::FileSystem::{GetLogicalDriveStringsW, QueryDosDeviceW};

/// Classic ETW `FileIo` kernel provider GUID (`{90cbdc39-4a3e-11d1-84f4-0000f80464e3}`).
pub(super) const FILEIO_PROVIDER_GUID: windows_sys::core::GUID =
    windows_sys::core::GUID::from_u128(0x90cbdc39_4a3e_11d1_84f4_0000f80464e3);

pub(super) const FILEIO_PROVIDER_GUID_STR: &str = "90cbdc39-4a3e-11d1-84f4-0000f80464e3";

const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_DELETE_ON_CLOSE: u32 = 0x0000_1000;

const REQUESTED_FILE_SUPERSEDE: u32 = 0;
const REQUESTED_FILE_OPEN: u32 = 1;

const FILE_SUPERSEDED: u64 = 0;
const FILE_OPENED: u64 = 1;
const FILE_CREATED: u64 = 2;
const FILE_OVERWRITTEN: u64 = 3;

const FILE_INFO_RENAME: u32 = 10;
const FILE_INFO_LINK: u32 = 11;
const FILE_INFO_DISPOSITION: u32 = 13;
const FILE_INFO_ALLOCATION: u32 = 19;
const FILE_INFO_END_OF_FILE: u32 = 20;
const FILE_INFO_DISPOSITION_EX: u32 = 64;
const FILE_INFO_RENAME_EX: u32 = 65;
const FILE_INFO_LINK_EX: u32 = 72;

const MAX_FILE_PATH_CACHE: usize = 16_384;
const MAX_PENDING_FILE_IRPS: usize = 4_096;
const MAX_PENDING_OP_ENDS: usize = 1_024;
const FILE_WRITE_COALESCE_WINDOW_MS: u64 = 1_000;
const MAX_FILE_WRITE_THROTTLE_KEYS: usize = 2_048;

pub(super) mod fileio_opcode {
    pub(crate) const NAME: u8 = 0;
    pub(crate) const FILE_CREATE: u8 = 32;
    pub(crate) const FILE_DELETE: u8 = 35;
    pub(crate) const FILE_RUNDOWN: u8 = 36;
    pub(crate) const CREATE: u8 = 64;
    #[cfg(test)]
    pub(crate) const CLEANUP: u8 = 65;
    pub(crate) const CLOSE: u8 = 66;
    pub(crate) const READ: u8 = 67;
    pub(crate) const WRITE: u8 = 68;
    pub(crate) const SET_INFO: u8 = 69;
    pub(crate) const DELETE: u8 = 70;
    pub(crate) const RENAME: u8 = 71;
    #[cfg(test)]
    pub(crate) const DIR_ENUM: u8 = 72;
    #[cfg(test)]
    pub(crate) const FLUSH: u8 = 73;
    #[cfg(test)]
    pub(crate) const QUERY_INFO: u8 = 74;
    pub(crate) const OP_END: u8 = 76;
    pub(crate) const DELETE_PATH: u8 = 79;
    pub(crate) const RENAME_PATH: u8 = 80;
    pub(crate) const SET_LINK_PATH: u8 = 81;
}

/// Filters out high-volume read, rundown, and metadata-only `FileIo` opcodes
/// inside the ETW callback before inspecting payload fields or cloning bytes.
pub(super) fn should_capture_in_callback(opcode: u8) -> bool {
    matches!(
        opcode,
        fileio_opcode::NAME
            | fileio_opcode::FILE_CREATE
            | fileio_opcode::FILE_DELETE
            | fileio_opcode::CREATE
            | fileio_opcode::CLOSE
            | fileio_opcode::WRITE
            | fileio_opcode::SET_INFO
            | fileio_opcode::DELETE
            | fileio_opcode::RENAME
            | fileio_opcode::OP_END
            | fileio_opcode::DELETE_PATH
            | fileio_opcode::RENAME_PATH
            | fileio_opcode::SET_LINK_PATH
    )
}

fn file_info_op_kind(info_class: u32) -> Option<FileIoOpKind> {
    match info_class {
        FILE_INFO_DISPOSITION | FILE_INFO_DISPOSITION_EX => Some(FileIoOpKind::Delete),
        FILE_INFO_RENAME | FILE_INFO_RENAME_EX => Some(FileIoOpKind::Rename),
        FILE_INFO_LINK | FILE_INFO_LINK_EX => Some(FileIoOpKind::Link),
        FILE_INFO_ALLOCATION | FILE_INFO_END_OF_FILE => Some(FileIoOpKind::Truncate),
        _ => None,
    }
}

fn is_mutating_info_class(info_class: u32) -> bool {
    file_info_op_kind(info_class).is_some()
}

fn read_u32_le_at(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_ptr_at(data: &[u8], offset: usize, pointer_size: usize) -> Option<u64> {
    match pointer_size {
        4 => read_u32_le_at(data, offset).map(u64::from),
        8 => {
            let bytes = data.get(offset..offset + 8)?;
            Some(u64::from_le_bytes(bytes.try_into().ok()?))
        }
        _ => None,
    }
}

/// Filters non-mutating `SetInfo` classes (such as `FilePositionInformation`)
/// inside the ETW callback before cloning the payload onto the file queue.
/// Truncated or unknown-version payloads are kept so `EtwEventProcessor` can
/// still report `ETW_DECODE_ERROR`.
pub(super) fn should_capture_payload_in_callback(
    opcode: u8,
    version: u8,
    pointer_size: usize,
    data: &[u8],
) -> bool {
    if !should_capture_in_callback(opcode) {
        return false;
    }
    if opcode == fileio_opcode::SET_INFO && matches!(pointer_size, 4 | 8) {
        let info_class = match version {
            3 => read_u32_le_at(data, 4 * pointer_size + 4),
            2 => read_u32_le_at(data, 5 * pointer_size),
            _ => None,
        };
        if let Some(info_class) = info_class {
            return is_mutating_info_class(info_class);
        }
    }
    true
}

/// Peeks the `IrpPtr` field from a captured `FileIo` v2/v3 request or `OpEnd`
/// payload without heap allocation.
pub(super) fn peek_file_irp_ptr(
    opcode: u8,
    version: u8,
    pointer_size: usize,
    data: &[u8],
) -> Option<u64> {
    if !matches!(pointer_size, 4 | 8) || !matches!(version, 2 | 3) {
        return None;
    }
    let offset = match opcode {
        fileio_opcode::CREATE
        | fileio_opcode::SET_INFO
        | fileio_opcode::DELETE
        | fileio_opcode::RENAME
        | fileio_opcode::OP_END
        | fileio_opcode::DELETE_PATH
        | fileio_opcode::RENAME_PATH
        | fileio_opcode::SET_LINK_PATH => 0,
        fileio_opcode::WRITE => 8,
        _ => return None,
    };
    read_ptr_at(data, offset, pointer_size)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FileIoRecord {
    Name {
        opcode: u8,
        file_object: u64,
        file_name: String,
    },
    Create {
        irp_ptr: u64,
        file_object: u64,
        ttid: Option<u32>,
        create_options: u32,
        file_attributes: u32,
        share_access: u32,
        open_path: String,
    },
    ReadWrite {
        is_write: bool,
        offset: u64,
        irp_ptr: u64,
        file_object: u64,
        file_key: u64,
        ttid: Option<u32>,
        io_size: u32,
        io_flags: u32,
    },
    SimpleOp {
        opcode: u8,
        irp_ptr: u64,
        file_object: u64,
        file_key: u64,
        ttid: Option<u32>,
    },
    Info {
        opcode: u8,
        irp_ptr: u64,
        file_object: u64,
        file_key: u64,
        extra_info: u64,
        ttid: Option<u32>,
        info_class: u32,
        file_name: Option<String>,
    },
    OpEnd {
        irp_ptr: u64,
        extra_info: u64,
        nt_status: u32,
    },
}

struct PayloadCursor<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> PayloadCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn u32_le(&mut self) -> Option<u32> {
        let bytes = self.data.get(self.position..self.position + 4)?;
        let value = u32::from_le_bytes(bytes.try_into().ok()?);
        self.position += 4;
        Some(value)
    }

    fn u64_le(&mut self) -> Option<u64> {
        let bytes = self.data.get(self.position..self.position + 8)?;
        let value = u64::from_le_bytes(bytes.try_into().ok()?);
        self.position += 8;
        Some(value)
    }

    fn pointer(&mut self, pointer_size: usize) -> Option<u64> {
        match pointer_size {
            4 => self.u32_le().map(u64::from),
            8 => self.u64_le(),
            _ => None,
        }
    }

    fn null_terminated_utf16(&mut self) -> Option<String> {
        let start = self.position;
        let mut end = start;
        while end + 1 < self.data.len() {
            if self.data[end] == 0 && self.data[end + 1] == 0 {
                let units = self.data[start..end]
                    .chunks_exact(2)
                    .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                    .collect::<Vec<_>>();
                self.position = end + 2;
                return Some(String::from_utf16_lossy(&units));
            }
            end += 2;
        }
        None
    }
}

pub(super) fn parse_file_io_event(
    opcode: u8,
    version: u8,
    pointer_size: usize,
    data: &[u8],
) -> Option<FileIoRecord> {
    if !matches!(pointer_size, 4 | 8) {
        return None;
    }
    let mut cursor = PayloadCursor::new(data);
    match version {
        0 | 1 => match opcode {
            fileio_opcode::NAME | fileio_opcode::FILE_CREATE => {
                let file_object = cursor.pointer(pointer_size)?;
                let file_name = cursor.null_terminated_utf16()?;
                Some(FileIoRecord::Name {
                    opcode,
                    file_object,
                    file_name,
                })
            }
            _ => None,
        },
        2 => parse_file_io_v2(&mut cursor, opcode, pointer_size),
        3 => parse_file_io_v3(&mut cursor, opcode, pointer_size),
        _ => None,
    }
}

fn parse_file_io_v2(
    cursor: &mut PayloadCursor<'_>,
    opcode: u8,
    pointer_size: usize,
) -> Option<FileIoRecord> {
    match opcode {
        fileio_opcode::NAME
        | fileio_opcode::FILE_CREATE
        | fileio_opcode::FILE_DELETE
        | fileio_opcode::FILE_RUNDOWN => Some(FileIoRecord::Name {
            opcode,
            file_object: cursor.pointer(pointer_size)?,
            file_name: cursor.null_terminated_utf16()?,
        }),
        fileio_opcode::CREATE => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let ttid = cursor.pointer(pointer_size)? as u32;
            let file_object = cursor.pointer(pointer_size)?;
            let create_options = cursor.u32_le()?;
            let file_attributes = cursor.u32_le()?;
            let share_access = cursor.u32_le()?;
            let open_path = cursor.null_terminated_utf16()?;
            Some(FileIoRecord::Create {
                irp_ptr,
                file_object,
                ttid: Some(ttid),
                create_options,
                file_attributes,
                share_access,
                open_path,
            })
        }
        fileio_opcode::READ | fileio_opcode::WRITE => {
            let offset = cursor.u64_le()?;
            let irp_ptr = cursor.pointer(pointer_size)?;
            let ttid = cursor.pointer(pointer_size)? as u32;
            let file_object = cursor.pointer(pointer_size)?;
            let file_key = cursor.pointer(pointer_size)?;
            let io_size = cursor.u32_le()?;
            let io_flags = cursor.u32_le()?;
            Some(FileIoRecord::ReadWrite {
                is_write: opcode == fileio_opcode::WRITE,
                offset,
                irp_ptr,
                file_object,
                file_key,
                ttid: Some(ttid),
                io_size,
                io_flags,
            })
        }
        65 | fileio_opcode::CLOSE | 73 => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let ttid = cursor.pointer(pointer_size)? as u32;
            let file_object = cursor.pointer(pointer_size)?;
            let file_key = cursor.pointer(pointer_size)?;
            Some(FileIoRecord::SimpleOp {
                opcode,
                irp_ptr,
                file_object,
                file_key,
                ttid: Some(ttid),
            })
        }
        fileio_opcode::SET_INFO | fileio_opcode::DELETE | fileio_opcode::RENAME | 74 | 75 => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let ttid = cursor.pointer(pointer_size)? as u32;
            let file_object = cursor.pointer(pointer_size)?;
            let file_key = cursor.pointer(pointer_size)?;
            let extra_info = cursor.pointer(pointer_size)?;
            let info_class = cursor.u32_le()?;
            Some(FileIoRecord::Info {
                opcode,
                irp_ptr,
                file_object,
                file_key,
                extra_info,
                ttid: Some(ttid),
                info_class,
                file_name: None,
            })
        }
        fileio_opcode::OP_END => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let extra_info = cursor.pointer(pointer_size)?;
            let nt_status = cursor.u32_le()?;
            Some(FileIoRecord::OpEnd {
                irp_ptr,
                extra_info,
                nt_status,
            })
        }
        _ => None,
    }
}

fn parse_file_io_v3(
    cursor: &mut PayloadCursor<'_>,
    opcode: u8,
    pointer_size: usize,
) -> Option<FileIoRecord> {
    match opcode {
        fileio_opcode::NAME
        | fileio_opcode::FILE_CREATE
        | fileio_opcode::FILE_DELETE
        | fileio_opcode::FILE_RUNDOWN => Some(FileIoRecord::Name {
            opcode,
            file_object: cursor.pointer(pointer_size)?,
            file_name: cursor.null_terminated_utf16()?,
        }),
        fileio_opcode::CREATE => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let file_object = cursor.pointer(pointer_size)?;
            let ttid = cursor.u32_le()?;
            let create_options = cursor.u32_le()?;
            let file_attributes = cursor.u32_le()?;
            let share_access = cursor.u32_le()?;
            let open_path = cursor.null_terminated_utf16()?;
            Some(FileIoRecord::Create {
                irp_ptr,
                file_object,
                ttid: Some(ttid),
                create_options,
                file_attributes,
                share_access,
                open_path,
            })
        }
        fileio_opcode::READ | fileio_opcode::WRITE => {
            let offset = cursor.u64_le()?;
            let irp_ptr = cursor.pointer(pointer_size)?;
            let file_object = cursor.pointer(pointer_size)?;
            let file_key = cursor.pointer(pointer_size)?;
            let ttid = cursor.u32_le()?;
            let io_size = cursor.u32_le()?;
            let io_flags = cursor.u32_le()?;
            Some(FileIoRecord::ReadWrite {
                is_write: opcode == fileio_opcode::WRITE,
                offset,
                irp_ptr,
                file_object,
                file_key,
                ttid: Some(ttid),
                io_size,
                io_flags,
            })
        }
        65 | fileio_opcode::CLOSE | 73 => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let file_object = cursor.pointer(pointer_size)?;
            let file_key = cursor.pointer(pointer_size)?;
            let ttid = cursor.u32_le()?;
            Some(FileIoRecord::SimpleOp {
                opcode,
                irp_ptr,
                file_object,
                file_key,
                ttid: Some(ttid),
            })
        }
        fileio_opcode::SET_INFO | fileio_opcode::DELETE | fileio_opcode::RENAME | 74 | 75 => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let file_object = cursor.pointer(pointer_size)?;
            let file_key = cursor.pointer(pointer_size)?;
            let extra_info = cursor.pointer(pointer_size)?;
            let ttid = cursor.u32_le()?;
            let info_class = cursor.u32_le()?;
            Some(FileIoRecord::Info {
                opcode,
                irp_ptr,
                file_object,
                file_key,
                extra_info,
                ttid: Some(ttid),
                info_class,
                file_name: None,
            })
        }
        fileio_opcode::DELETE_PATH
        | fileio_opcode::RENAME_PATH
        | fileio_opcode::SET_LINK_PATH => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let file_object = cursor.pointer(pointer_size)?;
            let file_key = cursor.pointer(pointer_size)?;
            let extra_info = cursor.pointer(pointer_size)?;
            let ttid = cursor.u32_le()?;
            let info_class = cursor.u32_le()?;
            let file_name = cursor.null_terminated_utf16()?;
            Some(FileIoRecord::Info {
                opcode,
                irp_ptr,
                file_object,
                file_key,
                extra_info,
                ttid: Some(ttid),
                info_class,
                file_name: Some(file_name),
            })
        }
        fileio_opcode::OP_END => {
            let irp_ptr = cursor.pointer(pointer_size)?;
            let extra_info = cursor.pointer(pointer_size)?;
            let nt_status = cursor.u32_le()?;
            Some(FileIoRecord::OpEnd {
                irp_ptr,
                extra_info,
                nt_status,
            })
        }
        _ => None,
    }
}

/// Maps Windows kernel NT device prefixes (e.g. `\Device\HarddiskVolume3`) to
/// user-space DOS drive prefixes (`C:`).
#[derive(Debug, Clone, Default)]
pub(super) struct NtDevicePathMapper {
    mappings: Vec<(String, String)>,
}

impl NtDevicePathMapper {
    pub(super) fn from_pairs(mut pairs: Vec<(String, String)>) -> Self {
        for (nt_prefix, dos_drive) in &mut pairs {
            while nt_prefix.ends_with('\\') {
                nt_prefix.pop();
            }
            while dos_drive.ends_with('\\') {
                dos_drive.pop();
            }
        }
        pairs.retain(|(nt_prefix, dos_drive)| !nt_prefix.is_empty() && !dos_drive.is_empty());
        pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        Self { mappings: pairs }
    }

    pub(super) fn from_system() -> Self {
        let required = unsafe { GetLogicalDriveStringsW(0, std::ptr::null_mut()) };
        if required == 0 {
            return Self::default();
        }
        let mut drive_buf = vec![0_u16; required as usize + 1];
        let written = unsafe { GetLogicalDriveStringsW(drive_buf.len() as u32, drive_buf.as_mut_ptr()) };
        if written == 0 {
            return Self::default();
        }
        let slice = &drive_buf[..(written as usize).min(drive_buf.len())];
        let mut pairs = Vec::new();
        for drive_units in slice.split(|&unit| unit == 0) {
            if drive_units.is_empty() {
                continue;
            }
            let drive = String::from_utf16_lossy(drive_units);
            let dos_drive = drive.trim_end_matches('\\').to_string();
            if dos_drive.is_empty() {
                continue;
            }
            let mut query_name: Vec<u16> = dos_drive.encode_utf16().collect();
            query_name.push(0);
            let mut target_buf = vec![0_u16; 512];
            let target_len = unsafe {
                QueryDosDeviceW(
                    query_name.as_ptr(),
                    target_buf.as_mut_ptr(),
                    target_buf.len() as u32,
                )
            };
            if target_len == 0 {
                continue;
            }
            if let Some(first_target) = target_buf[..(target_len as usize).min(target_buf.len())]
                .split(|&unit| unit == 0)
                .next()
                .filter(|units| !units.is_empty())
            {
                let nt_prefix = String::from_utf16_lossy(first_target);
                pairs.push((nt_prefix, dos_drive));
            }
        }
        Self::from_pairs(pairs)
    }

    pub(super) fn translate(&self, raw: &str) -> String {
        if let Some(rest) = strip_ascii_prefix_ignore_case(raw, "\\??\\")
            && looks_like_drive_path(rest)
        {
            return rest.to_string();
        }
        if let Some(rest) = strip_ascii_prefix_ignore_case(raw, "\\Device\\Mup\\") {
            return format!("\\\\{rest}");
        }
        for (nt_prefix, dos_drive) in &self.mappings {
            if let Some(rest) = strip_ascii_prefix_ignore_case(raw, nt_prefix)
                && (rest.is_empty() || rest.starts_with('\\'))
            {
                return format!("{dos_drive}{rest}");
            }
        }
        raw.to_string()
    }
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

fn looks_like_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn nt_status_is_error(status: u32) -> bool {
    (status >> 30) == 0b11
}

fn is_routine_probe_miss(status: u32) -> bool {
    matches!(
        status,
        0xC000_0034 // STATUS_OBJECT_NAME_NOT_FOUND
            | 0xC000_003A // STATUS_OBJECT_PATH_NOT_FOUND
            | 0xC000_003B // STATUS_OBJECT_PATH_SYNTAX_BAD
            | 0xC000_000F // STATUS_NO_SUCH_FILE
            | 0xC000_0103 // STATUS_NOT_A_DIRECTORY
            | 0xC000_00BA // STATUS_FILE_IS_A_DIRECTORY
            | 0xC000_0275 // STATUS_NOT_A_REPARSE_POINT
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileIoOutcome {
    Success,
    Failure(u32),
    Unknown,
}

impl FileIoOutcome {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure(_) => "failure",
            Self::Unknown => "unknown",
        }
    }

    pub(super) fn nt_status(self) -> Option<u32> {
        match self {
            Self::Failure(status) => Some(status),
            Self::Success => Some(0),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FileIoOpKind {
    Create,
    Write,
    Read,
    Delete,
    Rename,
    Link,
    Truncate,
}

impl FileIoOpKind {
    pub(super) fn event_name(self, is_failure_open: bool) -> &'static str {
        match self {
            Self::Create if is_failure_open => "FILE_OPEN",
            Self::Create => "FILE_CREATE",
            Self::Write => "FILE_WRITE",
            Self::Read => "FILE_READ",
            Self::Delete => "FILE_DELETE",
            Self::Rename => "FILE_RENAME",
            Self::Link => "FILE_LINK",
            Self::Truncate => "FILE_SET_INFO",
        }
    }

    pub(super) fn action_name(self, create_disposition: Option<&str>, is_failure_open: bool) -> &'static str {
        match self {
            Self::Create if is_failure_open => "open",
            Self::Create => match create_disposition {
                Some("overwritten") => "overwrite",
                Some("superseded") => "supersede",
                _ => "create",
            },
            Self::Write => "write",
            Self::Read => "read",
            Self::Delete => "delete",
            Self::Rename => "rename",
            Self::Link => "link",
            Self::Truncate => "truncate",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CorrelatedFileActivity {
    pub(super) sequence: u64,
    pub(super) timestamp_ms: u64,
    pub(super) pid: u32,
    pub(super) comm: Option<String>,
    pub(super) instance_id: u64,
    pub(super) ttid: Option<u32>,
    pub(super) opcode: u8,
    pub(super) version: u8,
    pub(super) event_id: u16,
    pub(super) header_flags: u16,
    pub(super) op_kind: FileIoOpKind,
    pub(super) mutation: bool,
    pub(super) outcome: FileIoOutcome,
    pub(super) path: Option<String>,
    pub(super) target_path: Option<String>,
    pub(super) create_disposition: Option<&'static str>,
    pub(super) offset: Option<u64>,
    pub(super) size: Option<u32>,
    pub(super) io_flags: Option<u32>,
    pub(super) info_class: Option<u32>,
    pub(super) file_object: u64,
    pub(super) file_key: u64,
    pub(super) irp_ptr: u64,
    pub(super) nt_status: Option<u32>,
}

impl CorrelatedFileActivity {
    pub(super) fn event_name(&self) -> &'static str {
        let is_failure_open =
            self.op_kind == FileIoOpKind::Create && matches!(self.outcome, FileIoOutcome::Failure(_)) && !self.mutation;
        self.op_kind.event_name(is_failure_open)
    }

    pub(super) fn action_name(&self) -> &'static str {
        let is_failure_open =
            self.op_kind == FileIoOpKind::Create && matches!(self.outcome, FileIoOutcome::Failure(_)) && !self.mutation;
        self.op_kind.action_name(self.create_disposition, is_failure_open)
    }
}

#[derive(Debug, Clone)]
struct PendingFileIrp {
    sequence: u64,
    timestamp_ms: u64,
    pid: u32,
    comm: Option<String>,
    instance_id: u64,
    ttid: Option<u32>,
    opcode: u8,
    version: u8,
    event_id: u16,
    header_flags: u16,
    op_kind: FileIoOpKind,
    irp_ptr: u64,
    file_object: u64,
    file_key: u64,
    path: Option<String>,
    target_path: Option<String>,
    create_options: u32,
    offset: Option<u64>,
    size: Option<u32>,
    io_flags: Option<u32>,
    info_class: Option<u32>,
}

#[derive(Debug)]
struct FilePathTable {
    capacity: usize,
    entries: HashMap<u64, String>,
    order: VecDeque<u64>,
    evicted: u64,
}

impl FilePathTable {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
            evicted: 0,
        }
    }

    fn insert(&mut self, key: u64, path: String) {
        if key == 0 || path.is_empty() {
            return;
        }
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = path;
            return;
        }
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if self.entries.remove(&oldest).is_some() {
                self.evicted = self.evicted.saturating_add(1);
            }
        }
        self.entries.insert(key, path);
        self.order.push_back(key);
    }

    fn lookup(&self, file_object: u64, file_key: u64) -> Option<String> {
        if file_object != 0
            && let Some(path) = self.entries.get(&file_object)
        {
            return Some(path.clone());
        }
        if file_key != 0
            && let Some(path) = self.entries.get(&file_key)
        {
            return Some(path.clone());
        }
        None
    }

    fn remove(&mut self, key: u64) {
        if key != 0 {
            self.entries.remove(&key);
        }
    }
}

#[derive(Debug)]
struct PendingIrpTable {
    capacity: usize,
    entries: HashMap<u64, PendingFileIrp>,
    order: VecDeque<u64>,
    evicted: u64,
}

fn is_path_enrichment_of(existing: &PendingFileIrp, incoming: &PendingFileIrp) -> bool {
    matches!(
        incoming.opcode,
        fileio_opcode::DELETE_PATH | fileio_opcode::RENAME_PATH | fileio_opcode::SET_LINK_PATH
    ) && matches!(
        existing.opcode,
        fileio_opcode::SET_INFO | fileio_opcode::DELETE | fileio_opcode::RENAME
    ) && existing.irp_ptr == incoming.irp_ptr
        && existing.pid == incoming.pid
        && existing.file_object == incoming.file_object
        && existing.op_kind == incoming.op_kind
}

impl PendingIrpTable {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
            evicted: 0,
        }
    }

    fn insert_and_collect_evicted(&mut self, irp: PendingFileIrp) -> Vec<PendingFileIrp> {
        let mut orphaned = Vec::new();
        let irp_ptr = irp.irp_ptr;
        if let Some(existing) = self.entries.get_mut(&irp_ptr)
            && is_path_enrichment_of(existing, &irp)
        {
            existing.opcode = irp.opcode;
            existing.event_id = irp.event_id;
            existing.header_flags = irp.header_flags;
            if existing.path.is_none() {
                existing.path = irp.path;
            }
            if irp.target_path.is_some() {
                existing.target_path = irp.target_path;
            }
            return orphaned;
        }
        if let Some(previous) = self.entries.insert(irp_ptr, irp) {
            self.evicted = self.evicted.saturating_add(1);
            orphaned.push(previous);
            return orphaned;
        }
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if oldest != irp_ptr
                && let Some(removed) = self.entries.remove(&oldest)
            {
                self.evicted = self.evicted.saturating_add(1);
                orphaned.push(removed);
            }
        }
        self.order.push_back(irp_ptr);
        orphaned
    }

    fn remove(&mut self, irp_ptr: u64) -> Option<PendingFileIrp> {
        self.entries.remove(&irp_ptr)
    }

    fn take_sorted(&mut self) -> Vec<PendingFileIrp> {
        self.order.clear();
        let mut items = std::mem::take(&mut self.entries)
            .into_values()
            .collect::<Vec<_>>();
        items.sort_by_key(|item| item.sequence);
        items
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug)]
struct PendingOpEnd {
    extra_info: u64,
    nt_status: u32,
}

#[derive(Debug)]
struct FileWriteThrottle {
    window_ms: u64,
    capacity: usize,
    last_emitted_ms: HashMap<(u64, String), u64>,
    order: VecDeque<(u64, String)>,
    suppressed_count: u64,
    evicted_keys: u64,
}

impl FileWriteThrottle {
    fn new(window_ms: u64, capacity: usize) -> Self {
        Self {
            window_ms,
            capacity: capacity.max(1),
            last_emitted_ms: HashMap::new(),
            order: VecDeque::new(),
            suppressed_count: 0,
            evicted_keys: 0,
        }
    }

    fn should_emit(&mut self, instance_id: u64, path: &str, timestamp_ms: u64) -> bool {
        let key = (instance_id, path.to_string());
        if let Some(prev_ms) = self.last_emitted_ms.get_mut(&key) {
            if timestamp_ms.abs_diff(*prev_ms) < self.window_ms {
                self.suppressed_count = self.suppressed_count.saturating_add(1);
                return false;
            }
            *prev_ms = (*prev_ms).max(timestamp_ms);
            return true;
        }
        while self.last_emitted_ms.len() >= self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if self.last_emitted_ms.remove(&oldest).is_some() {
                self.evicted_keys = self.evicted_keys.saturating_add(1);
            }
        }
        self.last_emitted_ms.insert(key.clone(), timestamp_ms);
        self.order.push_back(key);
        true
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct FileCorrelatorStats {
    pub(super) path_cache_evicted: u64,
    pub(super) pending_irp_evicted: u64,
    pub(super) writes_throttled: u64,
    pub(super) write_throttle_evicted_keys: u64,
    pub(super) pending_irps: usize,
    pub(super) filtered_probe_misses: u64,
}

#[derive(Debug)]
pub(super) struct FileIoCorrelator {
    mapper: NtDevicePathMapper,
    path_table: FilePathTable,
    pending_irps: PendingIrpTable,
    pending_op_ends: HashMap<u64, PendingOpEnd>,
    pending_op_end_order: VecDeque<u64>,
    write_throttle: FileWriteThrottle,
    filtered_probe_misses: u64,
}

impl FileIoCorrelator {
    pub(super) fn from_system() -> Self {
        Self::with_limits(
            NtDevicePathMapper::from_system(),
            MAX_FILE_PATH_CACHE,
            MAX_PENDING_FILE_IRPS,
            MAX_PENDING_OP_ENDS,
            FILE_WRITE_COALESCE_WINDOW_MS,
            MAX_FILE_WRITE_THROTTLE_KEYS,
        )
    }

    #[cfg(test)]
    pub(super) fn with_mapper(mapper: NtDevicePathMapper) -> Self {
        Self::with_limits(
            mapper,
            MAX_FILE_PATH_CACHE,
            MAX_PENDING_FILE_IRPS,
            MAX_PENDING_OP_ENDS,
            FILE_WRITE_COALESCE_WINDOW_MS,
            MAX_FILE_WRITE_THROTTLE_KEYS,
        )
    }

    fn with_limits(
        mapper: NtDevicePathMapper,
        path_capacity: usize,
        irp_capacity: usize,
        _op_end_capacity: usize,
        write_window_ms: u64,
        write_key_capacity: usize,
    ) -> Self {
        Self {
            mapper,
            path_table: FilePathTable::new(path_capacity),
            pending_irps: PendingIrpTable::new(irp_capacity),
            pending_op_ends: HashMap::new(),
            pending_op_end_order: VecDeque::new(),
            write_throttle: FileWriteThrottle::new(write_window_ms, write_key_capacity),
            filtered_probe_misses: 0,
        }
    }

    pub(super) fn stats(&self) -> FileCorrelatorStats {
        FileCorrelatorStats {
            path_cache_evicted: self.path_table.evicted,
            pending_irp_evicted: self.pending_irps.evicted,
            writes_throttled: self.write_throttle.suppressed_count,
            write_throttle_evicted_keys: self.write_throttle.evicted_keys,
            pending_irps: self.pending_irps.len(),
            filtered_probe_misses: self.filtered_probe_misses,
        }
    }

    pub(super) fn observe_name_or_close(&mut self, record: &FileIoRecord) {
        match record {
            FileIoRecord::Name {
                opcode,
                file_object,
                file_name,
            } => {
                if *opcode == fileio_opcode::FILE_DELETE {
                    self.path_table.remove(*file_object);
                } else {
                    let translated = self.mapper.translate(file_name);
                    self.path_table.insert(*file_object, translated);
                }
            }
            FileIoRecord::SimpleOp {
                opcode,
                file_object,
                ..
            } if *opcode == fileio_opcode::CLOSE => {
                // Only remove the handle-specific FileObject; FileKey may be shared.
                self.path_table.remove(*file_object);
            }
            _ => {}
        }
    }

    pub(super) fn observe_op_end(
        &mut self,
        irp_ptr: u64,
        extra_info: u64,
        nt_status: u32,
        stash_if_unmatched: bool,
    ) -> Vec<CorrelatedFileActivity> {
        if let Some(pending) = self.pending_irps.remove(irp_ptr) {
            return self
                .complete_pending(pending, Some((extra_info, nt_status)))
                .into_iter()
                .collect();
        }
        if stash_if_unmatched && irp_ptr != 0 {
            if !self.pending_op_ends.contains_key(&irp_ptr)
                && self.pending_op_ends.len() >= MAX_PENDING_OP_ENDS
                && let Some(oldest) = self.pending_op_end_order.pop_front()
            {
                self.pending_op_ends.remove(&oldest);
            }
            self.pending_op_ends
                .insert(irp_ptr, PendingOpEnd { extra_info, nt_status });
            self.pending_op_end_order.push_back(irp_ptr);
        }
        Vec::new()
    }

    pub(super) fn clear_stashed_op_ends(&mut self) {
        self.pending_op_ends.clear();
        self.pending_op_end_order.clear();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn observe_request(
        &mut self,
        sequence: u64,
        timestamp_ms: u64,
        pid: u32,
        comm: Option<String>,
        instance_id: u64,
        opcode: u8,
        version: u8,
        event_id: u16,
        header_flags: u16,
        record: FileIoRecord,
    ) -> Vec<CorrelatedFileActivity> {
        let Some(pending) = self.build_pending_irp(
            sequence,
            timestamp_ms,
            pid,
            comm,
            instance_id,
            opcode,
            version,
            event_id,
            header_flags,
            record,
        ) else {
            return Vec::new();
        };

        if let Some(op_end) = (pending.irp_ptr != 0)
            .then(|| self.pending_op_ends.remove(&pending.irp_ptr))
            .flatten()
        {
            return self
                .complete_pending(pending, Some((op_end.extra_info, op_end.nt_status)))
                .into_iter()
                .collect();
        }

        if pending.irp_ptr == 0 {
            return self.complete_pending(pending, None).into_iter().collect();
        }

        let evicted = self.pending_irps.insert_and_collect_evicted(pending);
        let mut emitted = Vec::new();
        for orphan in evicted {
            if let Some(activity) = self.complete_pending(orphan, None) {
                emitted.push(activity);
            }
        }
        emitted
    }

    pub(super) fn flush_pending(&mut self) -> Vec<CorrelatedFileActivity> {
        let mut emitted = Vec::new();
        for pending in self.pending_irps.take_sorted() {
            if let Some(activity) = self.complete_pending(pending, None) {
                emitted.push(activity);
            }
        }
        self.clear_stashed_op_ends();
        emitted
    }

    #[allow(clippy::too_many_arguments)]
    fn build_pending_irp(
        &self,
        sequence: u64,
        timestamp_ms: u64,
        pid: u32,
        comm: Option<String>,
        instance_id: u64,
        opcode: u8,
        version: u8,
        event_id: u16,
        header_flags: u16,
        record: FileIoRecord,
    ) -> Option<PendingFileIrp> {
        match record {
            FileIoRecord::Create {
                irp_ptr,
                file_object,
                ttid,
                create_options,
                open_path,
                ..
            } => Some(PendingFileIrp {
                sequence,
                timestamp_ms,
                pid,
                comm,
                instance_id,
                ttid,
                opcode,
                version,
                event_id,
                header_flags,
                op_kind: FileIoOpKind::Create,
                irp_ptr,
                file_object,
                file_key: 0,
                path: Some(self.mapper.translate(&open_path)),
                target_path: None,
                create_options,
                offset: None,
                size: None,
                io_flags: None,
                info_class: None,
            }),
            FileIoRecord::ReadWrite {
                is_write,
                offset,
                irp_ptr,
                file_object,
                file_key,
                ttid,
                io_size,
                io_flags,
            } => Some(PendingFileIrp {
                sequence,
                timestamp_ms,
                pid,
                comm,
                instance_id,
                ttid,
                opcode,
                version,
                event_id,
                header_flags,
                op_kind: if is_write {
                    FileIoOpKind::Write
                } else {
                    FileIoOpKind::Read
                },
                irp_ptr,
                file_object,
                file_key,
                path: self.path_table.lookup(file_object, file_key),
                target_path: None,
                create_options: 0,
                offset: Some(offset),
                size: Some(io_size),
                io_flags: Some(io_flags),
                info_class: None,
            }),
            FileIoRecord::Info {
                opcode: info_opcode,
                irp_ptr,
                file_object,
                file_key,
                ttid,
                info_class,
                file_name,
                ..
            } => {
                let op_kind = match info_opcode {
                    fileio_opcode::DELETE | fileio_opcode::DELETE_PATH => FileIoOpKind::Delete,
                    fileio_opcode::RENAME | fileio_opcode::RENAME_PATH => FileIoOpKind::Rename,
                    fileio_opcode::SET_LINK_PATH => FileIoOpKind::Link,
                    fileio_opcode::SET_INFO => file_info_op_kind(info_class)?,
                    _ => return None,
                };
                let translated_name = file_name
                    .filter(|name| !name.is_empty())
                    .map(|name| self.mapper.translate(&name));
                let looked_up = self.path_table.lookup(file_object, file_key);
                let (path, target_path) = match info_opcode {
                    fileio_opcode::DELETE_PATH => (looked_up.or(translated_name), None),
                    fileio_opcode::RENAME_PATH | fileio_opcode::SET_LINK_PATH => {
                        (looked_up.or_else(|| translated_name.clone()), translated_name)
                    }
                    _ => (looked_up, None),
                };
                Some(PendingFileIrp {
                    sequence,
                    timestamp_ms,
                    pid,
                    comm,
                    instance_id,
                    ttid,
                    opcode,
                    version,
                    event_id,
                    header_flags,
                    op_kind,
                    irp_ptr,
                    file_object,
                    file_key,
                    path,
                    target_path,
                    create_options: 0,
                    offset: None,
                    size: None,
                    io_flags: None,
                    info_class: Some(info_class),
                })
            }
            FileIoRecord::Name { .. } | FileIoRecord::SimpleOp { .. } | FileIoRecord::OpEnd { .. } => {
                None
            }
        }
    }

    fn complete_pending(
        &mut self,
        mut pending: PendingFileIrp,
        op_end: Option<(u64, u32)>,
    ) -> Option<CorrelatedFileActivity> {
        if pending.path.is_none() {
            pending.path = self.path_table.lookup(pending.file_object, pending.file_key);
        }
        let outcome = match op_end {
            Some((_, nt_status)) if nt_status_is_error(nt_status) => {
                FileIoOutcome::Failure(nt_status)
            }
            Some(_) => FileIoOutcome::Success,
            None => FileIoOutcome::Unknown,
        };
        let extra_info = op_end.map(|(info, _)| info);
        let delete_on_close = (pending.create_options & FILE_DELETE_ON_CLOSE) != 0;

        if pending.op_kind == FileIoOpKind::Create {
            match outcome {
                FileIoOutcome::Success => {
                    if let Some(path) = &pending.path {
                        self.path_table.insert(pending.file_object, path.clone());
                    }
                    let requested_disposition = (pending.create_options >> 24) & 0xFF;
                    let is_directory_open = (pending.create_options & FILE_DIRECTORY_FILE) != 0;
                    let status_is_plain_success = op_end.is_some_and(|(_, nt_status)| nt_status == 0);
                    let disposition = if !status_is_plain_success {
                        None
                    } else {
                        match extra_info {
                            Some(FILE_SUPERSEDED)
                                if requested_disposition == REQUESTED_FILE_SUPERSEDE
                                    && !is_directory_open =>
                            {
                                Some("superseded")
                            }
                            Some(FILE_OVERWRITTEN) if requested_disposition != REQUESTED_FILE_OPEN => {
                                Some("overwritten")
                            }
                            Some(FILE_CREATED) if requested_disposition != REQUESTED_FILE_OPEN => {
                                Some("created")
                            }
                            Some(FILE_OPENED) => Some("opened"),
                            _ => None,
                        }
                    };
                    if delete_on_close {
                        return Some(Self::finish_activity(
                            pending,
                            FileIoOpKind::Delete,
                            true,
                            outcome,
                            disposition,
                        ));
                    }
                    if !matches!(disposition, Some("created" | "overwritten" | "superseded")) {
                        // Read-only or non-mutating open of an existing file;
                        // path stays cached for later Write/Delete correlation.
                        return None;
                    }
                    return Some(Self::finish_activity(
                        pending,
                        FileIoOpKind::Create,
                        true,
                        outcome,
                        disposition,
                    ));
                }
                FileIoOutcome::Failure(nt_status) => {
                    if !delete_on_close && is_routine_probe_miss(nt_status) {
                        self.filtered_probe_misses = self.filtered_probe_misses.saturating_add(1);
                        return None;
                    }
                    return Some(Self::finish_activity(
                        pending,
                        if delete_on_close {
                            FileIoOpKind::Delete
                        } else {
                            FileIoOpKind::Create
                        },
                        delete_on_close,
                        outcome,
                        None,
                    ));
                }
                FileIoOutcome::Unknown => {
                    if !delete_on_close {
                        return None;
                    }
                    return Some(Self::finish_activity(
                        pending,
                        FileIoOpKind::Delete,
                        true,
                        outcome,
                        None,
                    ));
                }
            }
        }

        let mutation = !matches!(pending.op_kind, FileIoOpKind::Read);
        if pending.op_kind == FileIoOpKind::Write && outcome == FileIoOutcome::Success {
            let throttle_key = pending.path.as_deref().unwrap_or("");
            if !self
                .write_throttle
                .should_emit(pending.instance_id, throttle_key, pending.timestamp_ms)
            {
                return None;
            }
        }

        if matches!(pending.op_kind, FileIoOpKind::Rename | FileIoOpKind::Link)
            && outcome == FileIoOutcome::Success
            && let Some(target) = &pending.target_path
            && pending.path.as_ref() != Some(target)
            && pending.op_kind == FileIoOpKind::Rename
        {
            if pending.file_object != 0 {
                self.path_table.insert(pending.file_object, target.clone());
            }
            if pending.file_key != 0 {
                self.path_table.insert(pending.file_key, target.clone());
            }
        }

        let op_kind = pending.op_kind;
        Some(Self::finish_activity(
            pending, op_kind, mutation, outcome, None,
        ))
    }

    fn finish_activity(
        pending: PendingFileIrp,
        op_kind: FileIoOpKind,
        mutation: bool,
        outcome: FileIoOutcome,
        create_disposition: Option<&'static str>,
    ) -> CorrelatedFileActivity {
        CorrelatedFileActivity {
            sequence: pending.sequence,
            timestamp_ms: pending.timestamp_ms,
            pid: pending.pid,
            comm: pending.comm,
            instance_id: pending.instance_id,
            ttid: pending.ttid,
            opcode: pending.opcode,
            version: pending.version,
            event_id: pending.event_id,
            header_flags: pending.header_flags,
            op_kind,
            mutation,
            outcome,
            path: pending.path,
            target_path: pending.target_path,
            create_disposition,
            offset: pending.offset,
            size: pending.size,
            io_flags: pending.io_flags,
            info_class: pending.info_class,
            file_object: pending.file_object,
            file_key: pending.file_key,
            irp_ptr: pending.irp_ptr,
            nt_status: outcome.nt_status(),
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn push_ptr(buf: &mut Vec<u8>, pointer_size: usize, val: u64) {
        if pointer_size == 4 {
            buf.extend((val as u32).to_le_bytes());
        } else {
            buf.extend(val.to_le_bytes());
        }
    }

    fn push_utf16z(buf: &mut Vec<u8>, text: &str) {
        for unit in text.encode_utf16() {
            buf.extend(unit.to_le_bytes());
        }
        buf.extend([0_u8, 0_u8]);
    }

    pub(crate) fn build_name_payload(
        pointer_size: usize,
        file_object: u64,
        file_name: &str,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        push_ptr(&mut buf, pointer_size, file_object);
        push_utf16z(&mut buf, file_name);
        buf
    }

    pub(crate) fn build_create_v3_payload(
        pointer_size: usize,
        irp_ptr: u64,
        file_object: u64,
        ttid: u32,
        create_options: u32,
        file_attributes: u32,
        share_access: u32,
        open_path: &str,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        push_ptr(&mut buf, pointer_size, irp_ptr);
        push_ptr(&mut buf, pointer_size, file_object);
        buf.extend(ttid.to_le_bytes());
        buf.extend(create_options.to_le_bytes());
        buf.extend(file_attributes.to_le_bytes());
        buf.extend(share_access.to_le_bytes());
        push_utf16z(&mut buf, open_path);
        buf
    }

    pub(crate) fn build_create_v2_payload(
        pointer_size: usize,
        irp_ptr: u64,
        ttid: u64,
        file_object: u64,
        create_options: u32,
        file_attributes: u32,
        share_access: u32,
        open_path: &str,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        push_ptr(&mut buf, pointer_size, irp_ptr);
        push_ptr(&mut buf, pointer_size, ttid);
        push_ptr(&mut buf, pointer_size, file_object);
        buf.extend(create_options.to_le_bytes());
        buf.extend(file_attributes.to_le_bytes());
        buf.extend(share_access.to_le_bytes());
        push_utf16z(&mut buf, open_path);
        buf
    }

    pub(crate) fn build_rw_v3_payload(
        pointer_size: usize,
        offset: u64,
        irp_ptr: u64,
        file_object: u64,
        file_key: u64,
        ttid: u32,
        io_size: u32,
        io_flags: u32,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend(offset.to_le_bytes());
        push_ptr(&mut buf, pointer_size, irp_ptr);
        push_ptr(&mut buf, pointer_size, file_object);
        push_ptr(&mut buf, pointer_size, file_key);
        buf.extend(ttid.to_le_bytes());
        buf.extend(io_size.to_le_bytes());
        buf.extend(io_flags.to_le_bytes());
        buf
    }

    pub(crate) fn build_info_v3_payload(
        pointer_size: usize,
        irp_ptr: u64,
        file_object: u64,
        file_key: u64,
        extra_info: u64,
        ttid: u32,
        info_class: u32,
        file_name: Option<&str>,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        push_ptr(&mut buf, pointer_size, irp_ptr);
        push_ptr(&mut buf, pointer_size, file_object);
        push_ptr(&mut buf, pointer_size, file_key);
        push_ptr(&mut buf, pointer_size, extra_info);
        buf.extend(ttid.to_le_bytes());
        buf.extend(info_class.to_le_bytes());
        if let Some(name) = file_name {
            push_utf16z(&mut buf, name);
        }
        buf
    }

    pub(crate) fn build_simple_v3_payload(
        pointer_size: usize,
        irp_ptr: u64,
        file_object: u64,
        file_key: u64,
        ttid: u32,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        push_ptr(&mut buf, pointer_size, irp_ptr);
        push_ptr(&mut buf, pointer_size, file_object);
        push_ptr(&mut buf, pointer_size, file_key);
        buf.extend(ttid.to_le_bytes());
        buf
    }

    pub(crate) fn build_op_end_payload(
        pointer_size: usize,
        irp_ptr: u64,
        extra_info: u64,
        nt_status: u32,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        push_ptr(&mut buf, pointer_size, irp_ptr);
        push_ptr(&mut buf, pointer_size, extra_info);
        buf.extend(nt_status.to_le_bytes());
        buf
    }

    #[test]
    fn parses_v3_and_v2_file_io_layouts_for_32_and_64_bit_pointers() {
        for ptr_size in [4, 8] {
            let name_rec = parse_file_io_event(
                fileio_opcode::FILE_RUNDOWN,
                3,
                ptr_size,
                &build_name_payload(ptr_size, 0x1000, r"\Device\HarddiskVolume3\a.txt"),
            )
            .unwrap();
            assert_eq!(
                name_rec,
                FileIoRecord::Name {
                    opcode: fileio_opcode::FILE_RUNDOWN,
                    file_object: 0x1000,
                    file_name: r"\Device\HarddiskVolume3\a.txt".to_string(),
                }
            );

            let create_v3 = parse_file_io_event(
                fileio_opcode::CREATE,
                3,
                ptr_size,
                &build_create_v3_payload(ptr_size, 0x2000, 0x1000, 77, 0x40, 0x80, 7, r"C:\tmp\x.txt"),
            )
            .unwrap();
            assert_eq!(
                create_v3,
                FileIoRecord::Create {
                    irp_ptr: 0x2000,
                    file_object: 0x1000,
                    ttid: Some(77),
                    create_options: 0x40,
                    file_attributes: 0x80,
                    share_access: 7,
                    open_path: r"C:\tmp\x.txt".to_string(),
                }
            );

            let create_v2 = parse_file_io_event(
                fileio_opcode::CREATE,
                2,
                ptr_size,
                &build_create_v2_payload(ptr_size, 0x2000, 88, 0x1000, 0x10, 0x20, 3, r"C:\v2.txt"),
            )
            .unwrap();
            assert_eq!(
                create_v2,
                FileIoRecord::Create {
                    irp_ptr: 0x2000,
                    file_object: 0x1000,
                    ttid: Some(88),
                    create_options: 0x10,
                    file_attributes: 0x20,
                    share_access: 3,
                    open_path: r"C:\v2.txt".to_string(),
                }
            );

            let write_v3 = parse_file_io_event(
                fileio_opcode::WRITE,
                3,
                ptr_size,
                &build_rw_v3_payload(ptr_size, 512, 0x3000, 0x1000, 0x9000, 44, 128, 2),
            )
            .unwrap();
            assert_eq!(
                write_v3,
                FileIoRecord::ReadWrite {
                    is_write: true,
                    offset: 512,
                    irp_ptr: 0x3000,
                    file_object: 0x1000,
                    file_key: 0x9000,
                    ttid: Some(44),
                    io_size: 128,
                    io_flags: 2,
                }
            );

            let rename_path = parse_file_io_event(
                fileio_opcode::RENAME_PATH,
                3,
                ptr_size,
                &build_info_v3_payload(
                    ptr_size,
                    0x4000,
                    0x1000,
                    0x9000,
                    0,
                    55,
                    FILE_INFO_RENAME_EX,
                    Some(r"\Device\HarddiskVolume3\b.txt"),
                ),
            )
            .unwrap();
            assert_eq!(
                rename_path,
                FileIoRecord::Info {
                    opcode: fileio_opcode::RENAME_PATH,
                    irp_ptr: 0x4000,
                    file_object: 0x1000,
                    file_key: 0x9000,
                    extra_info: 0,
                    ttid: Some(55),
                    info_class: FILE_INFO_RENAME_EX,
                    file_name: Some(r"\Device\HarddiskVolume3\b.txt".to_string()),
                }
            );

            let op_end = parse_file_io_event(
                fileio_opcode::OP_END,
                3,
                ptr_size,
                &build_op_end_payload(ptr_size, 0x2000, FILE_CREATED, 0),
            )
            .unwrap();
            assert_eq!(
                op_end,
                FileIoRecord::OpEnd {
                    irp_ptr: 0x2000,
                    extra_info: FILE_CREATED,
                    nt_status: 0,
                }
            );

            let close_v3 = parse_file_io_event(
                fileio_opcode::CLOSE,
                3,
                ptr_size,
                &build_simple_v3_payload(ptr_size, 0x5000, 0x1000, 0x9000, 66),
            )
            .unwrap();
            assert_eq!(
                close_v3,
                FileIoRecord::SimpleOp {
                    opcode: fileio_opcode::CLOSE,
                    irp_ptr: 0x5000,
                    file_object: 0x1000,
                    file_key: 0x9000,
                    ttid: Some(66),
                }
            );
        }
    }

    #[test]
    fn rejects_unsupported_versions_truncation_and_unterminated_strings() {
        assert!(parse_file_io_event(fileio_opcode::CREATE, 4, 8, &[0; 64]).is_none());
        assert!(parse_file_io_event(fileio_opcode::CREATE, 3, 2, &[0; 64]).is_none());
        assert!(parse_file_io_event(fileio_opcode::OP_END, 3, 8, &[0; 10]).is_none());

        // Create string missing NUL terminator
        let mut unterminated = build_create_v3_payload(8, 1, 2, 3, 0, 0, 0, "abc");
        unterminated.truncate(unterminated.len() - 2);
        assert!(parse_file_io_event(fileio_opcode::CREATE, 3, 8, &unterminated).is_none());
    }

    #[test]
    fn callback_allowlist_filters_high_volume_reads_rundowns_and_metadata_queries() {
        for allowed in [
            fileio_opcode::NAME,
            fileio_opcode::FILE_CREATE,
            fileio_opcode::FILE_DELETE,
            fileio_opcode::CREATE,
            fileio_opcode::CLOSE,
            fileio_opcode::WRITE,
            fileio_opcode::SET_INFO,
            fileio_opcode::DELETE,
            fileio_opcode::RENAME,
            fileio_opcode::OP_END,
            fileio_opcode::DELETE_PATH,
            fileio_opcode::RENAME_PATH,
            fileio_opcode::SET_LINK_PATH,
        ] {
            assert!(should_capture_in_callback(allowed), "opcode {allowed}");
        }
        for dropped in [
            fileio_opcode::FILE_RUNDOWN,
            fileio_opcode::CLEANUP,
            fileio_opcode::READ,
            fileio_opcode::DIR_ENUM,
            fileio_opcode::FLUSH,
            fileio_opcode::QUERY_INFO,
            75,
            77,
        ] {
            assert!(!should_capture_in_callback(dropped), "opcode {dropped}");
        }
    }

    #[test]
    fn callback_payload_filter_drops_non_mutating_set_info_and_peeks_irp_ptrs() {
        for ptr_size in [4, 8] {
            let mutating_set_info_v3 = build_info_v3_payload(
                ptr_size,
                0x1111,
                0x2000,
                0x3000,
                0,
                10,
                FILE_INFO_END_OF_FILE,
                None,
            );
            assert!(should_capture_payload_in_callback(
                fileio_opcode::SET_INFO,
                3,
                ptr_size,
                &mutating_set_info_v3,
            ));

            let position_set_info_v3 = build_info_v3_payload(
                ptr_size,
                0x1111,
                0x2000,
                0x3000,
                0,
                10,
                14, // FilePositionInformation
                None,
            );
            assert!(!should_capture_payload_in_callback(
                fileio_opcode::SET_INFO,
                3,
                ptr_size,
                &position_set_info_v3,
            ));

            // v2 SetInfo layout: IrpPtr(ptr), TTID(ptr), FileObject(ptr), FileKey(ptr), ExtraInfo(ptr), InfoClass(u32)
            let mut set_info_v2_pos = Vec::new();
            for val in [0x1111_u64, 10, 0x2000, 0x3000, 0] {
                push_ptr(&mut set_info_v2_pos, ptr_size, val);
            }
            set_info_v2_pos.extend(14_u32.to_le_bytes());
            assert!(!should_capture_payload_in_callback(
                fileio_opcode::SET_INFO,
                2,
                ptr_size,
                &set_info_v2_pos,
            ));
            let mut set_info_v2_mut = set_info_v2_pos[..5 * ptr_size].to_vec();
            set_info_v2_mut.extend(FILE_INFO_DISPOSITION.to_le_bytes());
            assert!(should_capture_payload_in_callback(
                fileio_opcode::SET_INFO,
                2,
                ptr_size,
                &set_info_v2_mut,
            ));

            // Truncated SetInfo must still pass through to trigger decode diagnostic.
            assert!(should_capture_payload_in_callback(
                fileio_opcode::SET_INFO,
                3,
                ptr_size,
                &[0_u8; 4],
            ));

            let create = build_create_v3_payload(
                ptr_size,
                0xCAFE,
                0x5000,
                1,
                0,
                0,
                0,
                r"C:\a.txt",
            );
            assert_eq!(
                peek_file_irp_ptr(fileio_opcode::CREATE, 3, ptr_size, &create),
                Some(0xCAFE)
            );
            let write = build_rw_v3_payload(ptr_size, 128, 0xBEEF, 0x5000, 0, 1, 64, 0);
            assert_eq!(
                peek_file_irp_ptr(fileio_opcode::WRITE, 3, ptr_size, &write),
                Some(0xBEEF)
            );
            let op_end = build_op_end_payload(ptr_size, 0xBEEF, 64, 0);
            assert_eq!(
                peek_file_irp_ptr(fileio_opcode::OP_END, 3, ptr_size, &op_end),
                Some(0xBEEF)
            );
            let rename_path = build_info_v3_payload(
                ptr_size,
                0xDEAD,
                0x5000,
                0,
                0,
                1,
                FILE_INFO_RENAME_EX,
                Some(r"C:\b.txt"),
            );
            assert_eq!(
                peek_file_irp_ptr(fileio_opcode::RENAME_PATH, 3, ptr_size, &rename_path),
                Some(0xDEAD)
            );
            let close = build_simple_v3_payload(ptr_size, 0x9999, 0x5000, 0, 1);
            assert_eq!(
                peek_file_irp_ptr(fileio_opcode::CLOSE, 3, ptr_size, &close),
                None
            );
        }
    }

    #[test]
    fn nt_device_path_mapper_translates_prefixes_and_preserves_boundaries() {
        let mapper = NtDevicePathMapper::from_pairs(vec![
            (r"\Device\HarddiskVolume1".to_string(), "C:".to_string()),
            (r"\Device\HarddiskVolume10".to_string(), "D:".to_string()),
        ]);

        assert_eq!(
            mapper.translate(r"\device\harddiskvolume1\Users\dev\a.txt"),
            r"C:\Users\dev\a.txt"
        );
        assert_eq!(
            mapper.translate(r"\Device\HarddiskVolume10\data\b.bin"),
            r"D:\data\b.bin"
        );
        assert_eq!(
            mapper.translate(r"\Device\HarddiskVolume12\other.txt"),
            r"\Device\HarddiskVolume12\other.txt"
        );
        assert_eq!(mapper.translate(r"\??\C:\work\test.rs"), r"C:\work\test.rs");
        assert_eq!(
            mapper.translate(r"\Device\Mup\server\share\doc.md"),
            r"\\server\share\doc.md"
        );
    }

    #[test]
    fn correlator_handles_create_open_write_failures_reads_and_unknown_outcomes() {
        let mapper = NtDevicePathMapper::from_pairs(vec![(
            r"\Device\HarddiskVolume3".to_string(),
            "C:".to_string(),
        )]);
        let mut correlator = FileIoCorrelator::with_limits(mapper, 16, 2, 16, 1_000, 16);

        // 1. Existing file opened read-only -> NOT emitted as mutation, but caches FileObject path.
        let open_rec = FileIoRecord::Create {
            irp_ptr: 0x101,
            file_object: 0xA1,
            ttid: Some(1),
            create_options: 0,
            file_attributes: 0x80,
            share_access: 1,
            open_path: r"\Device\HarddiskVolume3\repo\existing.txt".to_string(),
        };
        assert!(correlator
            .observe_request(1, 1_000, 200, Some("app.exe".into()), 2, fileio_opcode::CREATE, 3, 64, 0, open_rec)
            .is_empty());
        assert!(correlator.observe_op_end(0x101, FILE_OPENED, 0, false).is_empty());

        // 2. Subsequent Write on the cached FileObject resolves path and succeeds.
        let write_rec = FileIoRecord::ReadWrite {
            is_write: true,
            offset: 0,
            irp_ptr: 0x102,
            file_object: 0xA1,
            file_key: 0,
            ttid: Some(1),
            io_size: 42,
            io_flags: 0,
        };
        assert!(correlator
            .observe_request(2, 1_010, 200, Some("app.exe".into()), 2, fileio_opcode::WRITE, 3, 68, 0, write_rec)
            .is_empty());
        let write_done = correlator.observe_op_end(0x102, 42, 0, false);
        assert_eq!(write_done.len(), 1);
        assert_eq!(write_done[0].event_name(), "FILE_WRITE");
        assert_eq!(write_done[0].action_name(), "write");
        assert!(write_done[0].mutation);
        assert_eq!(write_done[0].outcome, FileIoOutcome::Success);
        assert_eq!(write_done[0].path.as_deref(), Some(r"C:\repo\existing.txt"));

        // 3. Routine missing/directory open probes are filtered, real access denied failure surfaces.
        let probe_miss = FileIoRecord::Create {
            irp_ptr: 0x103,
            file_object: 0,
            ttid: Some(1),
            create_options: 0,
            file_attributes: 0,
            share_access: 1,
            open_path: r"\Device\HarddiskVolume3\repo\missing.dll".to_string(),
        };
        correlator.observe_request(3, 1_020, 200, Some("app.exe".into()), 2, fileio_opcode::CREATE, 3, 64, 0, probe_miss);
        assert!(correlator.observe_op_end(0x103, 0, 0xC000_0034, false).is_empty());

        let dir_probe = FileIoRecord::Create {
            irp_ptr: 0x106,
            file_object: 0,
            ttid: Some(1),
            create_options: 0,
            file_attributes: 0,
            share_access: 1,
            open_path: r"\Device\HarddiskVolume3\Windows\system32\catroot".to_string(),
        };
        correlator.observe_request(3, 1_021, 200, Some("app.exe".into()), 2, fileio_opcode::CREATE, 3, 64, 0, dir_probe);
        assert!(correlator.observe_op_end(0x106, 0, 0xC000_00BA, false).is_empty());
        assert_eq!(correlator.stats().filtered_probe_misses, 2);

        let denied_open = FileIoRecord::Create {
            irp_ptr: 0x104,
            file_object: 0,
            ttid: Some(1),
            create_options: 0,
            file_attributes: 0,
            share_access: 0,
            open_path: r"\Device\HarddiskVolume3\repo\secret.txt".to_string(),
        };
        correlator.observe_request(4, 1_030, 200, Some("app.exe".into()), 2, fileio_opcode::CREATE, 3, 64, 0, denied_open);
        let denied = correlator.observe_op_end(0x104, 0, 0xC000_0022, false);
        assert_eq!(denied.len(), 1);
        assert_eq!(denied[0].event_name(), "FILE_OPEN");
        assert_eq!(denied[0].action_name(), "open");
        assert!(!denied[0].mutation);
        assert_eq!(denied[0].outcome, FileIoOutcome::Failure(0xC000_0022));
        assert_eq!(denied[0].path.as_deref(), Some(r"C:\repo\secret.txt"));

        // 4. Direct Read record is never labeled as mutation.
        let read_rec = FileIoRecord::ReadWrite {
            is_write: false,
            offset: 0,
            irp_ptr: 0x105,
            file_object: 0xA1,
            file_key: 0,
            ttid: Some(1),
            io_size: 16,
            io_flags: 0,
        };
        correlator.observe_request(5, 1_040, 200, Some("app.exe".into()), 2, fileio_opcode::READ, 3, 67, 0, read_rec);
        let read_done = correlator.observe_op_end(0x105, 16, 0, false);
        assert_eq!(read_done.len(), 1);
        assert_eq!(read_done[0].event_name(), "FILE_READ");
        assert_eq!(read_done[0].action_name(), "read");
        assert!(!read_done[0].mutation);

        // 5. Pending IRP eviction/flush emits Unknown outcome without inventing NtStatus.
        let mut evicted_unknown = Vec::new();
        for (idx, irp_ptr) in [(6, 0x201), (7, 0x202), (8, 0x203)] {
            evicted_unknown.extend(correlator.observe_request(
                idx,
                2_050 + idx,
                200,
                Some("app.exe".into()),
                2,
                fileio_opcode::WRITE,
                3,
                u16::from(fileio_opcode::WRITE),
                0,
                FileIoRecord::ReadWrite {
                    is_write: true,
                    offset: 0,
                    irp_ptr,
                    file_object: 0xA1,
                    file_key: 0,
                    ttid: Some(1),
                    io_size: 8,
                    io_flags: 0,
                },
            ));
        }
        assert_eq!(evicted_unknown.len(), 1);
        assert_eq!(evicted_unknown[0].outcome, FileIoOutcome::Unknown);
        assert!(evicted_unknown[0].nt_status.is_none());

        let flushed = correlator.flush_pending();
        assert_eq!(correlator.stats().pending_irp_evicted, 1);
        assert_eq!(flushed.len(), 2);
        assert!(flushed.iter().all(|item| item.outcome == FileIoOutcome::Unknown && item.nt_status.is_none()));
    }

    #[test]
    fn write_throttle_coalesces_successful_writes_without_dropping_failures() {
        let mut correlator = FileIoCorrelator::with_limits(NtDevicePathMapper::default(), 16, 16, 16, 1_000, 16);
        correlator.observe_name_or_close(&FileIoRecord::Name {
            opcode: fileio_opcode::NAME,
            file_object: 0xB1,
            file_name: r"C:\tmp\log.txt".to_string(),
        });

        for (seq, ts_ms, irp_ptr, nt_status) in [
            (1, 1_000, 0x301, 0),
            (2, 1_200, 0x302, 0),
            (3, 1_400, 0x303, 0xC000_007F),
            (4, 2_050, 0x304, 0),
        ] {
            correlator.observe_request(
                seq,
                ts_ms,
                200,
                Some("app.exe".into()),
                2,
                fileio_opcode::WRITE,
                3,
                u16::from(fileio_opcode::WRITE),
                0,
                FileIoRecord::ReadWrite {
                    is_write: true,
                    offset: 0,
                    irp_ptr,
                    file_object: 0xB1,
                    file_key: 0,
                    ttid: Some(1),
                    io_size: 16,
                    io_flags: 0,
                },
            );
            let done = correlator.observe_op_end(irp_ptr, 0, nt_status, false);
            match seq {
                2 => assert!(done.is_empty()),
                3 => {
                    assert_eq!(done.len(), 1);
                    assert_eq!(done[0].outcome, FileIoOutcome::Failure(0xC000_007F));
                }
                _ => {
                    assert_eq!(done.len(), 1);
                    assert_eq!(done[0].outcome, FileIoOutcome::Success);
                }
            }
        }
        assert_eq!(correlator.stats().writes_throttled, 1);
    }

    #[test]
    fn merges_windows_legacy_and_path_operation_twins_on_same_irp() {
        let mut correlator = FileIoCorrelator::with_mapper(NtDevicePathMapper::from_pairs(vec![(
            r"\Device\HarddiskVolume3".to_string(),
            "C:".to_string(),
        )]));
        correlator.observe_name_or_close(&FileIoRecord::Name {
            opcode: fileio_opcode::NAME,
            file_object: 0x5000,
            file_name: r"\Device\HarddiskVolume3\repo\created.txt".to_string(),
        });

        // 1. Legacy RENAME (71) followed by RENAME_PATH (80) sharing the same IRP.
        assert!(
            correlator
                .observe_request(
                    1,
                    1_000,
                    200,
                    Some("app.exe".into()),
                    2,
                    fileio_opcode::RENAME,
                    3,
                    0,
                    0,
                    FileIoRecord::Info {
                        opcode: fileio_opcode::RENAME,
                        irp_ptr: 0xABCD,
                        file_object: 0x5000,
                        file_key: 0x9000,
                        extra_info: 0,
                        ttid: Some(1),
                        info_class: FILE_INFO_RENAME,
                        file_name: None,
                    },
                )
                .is_empty()
        );
        assert!(
            correlator
                .observe_request(
                    2,
                    1_001,
                    200,
                    Some("app.exe".into()),
                    2,
                    fileio_opcode::RENAME_PATH,
                    3,
                    0,
                    0,
                    FileIoRecord::Info {
                        opcode: fileio_opcode::RENAME_PATH,
                        irp_ptr: 0xABCD,
                        file_object: 0x5000,
                        file_key: 0x9000,
                        extra_info: 0,
                        ttid: Some(1),
                        info_class: FILE_INFO_RENAME,
                        file_name: Some(r"\Device\HarddiskVolume3\repo\renamed.txt".to_string()),
                    },
                )
                .is_empty()
        );
        assert_eq!(correlator.stats().pending_irp_evicted, 0);
        let renamed = correlator.observe_op_end(0xABCD, 0, 0, false);
        assert_eq!(renamed.len(), 1);
        assert_eq!(renamed[0].event_name(), "FILE_RENAME");
        assert_eq!(renamed[0].outcome, FileIoOutcome::Success);
        assert_eq!(renamed[0].path.as_deref(), Some(r"C:\repo\created.txt"));
        assert_eq!(
            renamed[0].target_path.as_deref(),
            Some(r"C:\repo\renamed.txt")
        );

        // 2. Legacy DELETE (70) followed by DELETE_PATH (79) sharing the same IRP.
        assert!(
            correlator
                .observe_request(
                    3,
                    1_010,
                    200,
                    Some("app.exe".into()),
                    2,
                    fileio_opcode::DELETE,
                    3,
                    0,
                    0,
                    FileIoRecord::Info {
                        opcode: fileio_opcode::DELETE,
                        irp_ptr: 0xABCD,
                        file_object: 0x5000,
                        file_key: 0x9000,
                        extra_info: 0,
                        ttid: Some(1),
                        info_class: FILE_INFO_DISPOSITION_EX,
                        file_name: None,
                    },
                )
                .is_empty()
        );
        assert!(
            correlator
                .observe_request(
                    4,
                    1_011,
                    200,
                    Some("app.exe".into()),
                    2,
                    fileio_opcode::DELETE_PATH,
                    3,
                    0,
                    0,
                    FileIoRecord::Info {
                        opcode: fileio_opcode::DELETE_PATH,
                        irp_ptr: 0xABCD,
                        file_object: 0x5000,
                        file_key: 0x9000,
                        extra_info: 0,
                        ttid: Some(1),
                        info_class: FILE_INFO_DISPOSITION_EX,
                        file_name: Some(r"\Device\HarddiskVolume3\repo\renamed.txt".to_string()),
                    },
                )
                .is_empty()
        );
        assert_eq!(correlator.stats().pending_irp_evicted, 0);
        let deleted = correlator.observe_op_end(0xABCD, 0, 0, false);
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0].event_name(), "FILE_DELETE");
        assert_eq!(deleted[0].outcome, FileIoOutcome::Success);
        assert_eq!(deleted[0].path.as_deref(), Some(r"C:\repo\renamed.txt"));

        // 3. Unrelated op_kind reusing the same IrpPtr still evicts prior IRP as Unknown.
        assert!(
            correlator
                .observe_request(
                    5,
                    1_020,
                    200,
                    Some("app.exe".into()),
                    2,
                    fileio_opcode::DELETE_PATH,
                    3,
                    0,
                    0,
                    FileIoRecord::Info {
                        opcode: fileio_opcode::DELETE_PATH,
                        irp_ptr: 0xEF01,
                        file_object: 0x5000,
                        file_key: 0x9000,
                        extra_info: 0,
                        ttid: Some(1),
                        info_class: FILE_INFO_DISPOSITION_EX,
                        file_name: Some(r"\Device\HarddiskVolume3\repo\renamed.txt".to_string()),
                    },
                )
                .is_empty()
        );
        let evicted = correlator.observe_request(
            6,
            1_025,
            200,
            Some("app.exe".into()),
            2,
            fileio_opcode::WRITE,
            3,
            0,
            0,
            FileIoRecord::ReadWrite {
                is_write: true,
                offset: 0,
                irp_ptr: 0xEF01,
                file_object: 0x5000,
                file_key: 0x9000,
                ttid: Some(1),
                io_size: 8,
                io_flags: 0,
            },
        );
        assert_eq!(correlator.stats().pending_irp_evicted, 1);
        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].event_name(), "FILE_DELETE");
        assert_eq!(evicted[0].outcome, FileIoOutcome::Unknown);
    }

    #[test]
    fn create_disposition_filters_false_supersede_on_file_open_directories_and_reparse() {
        let mut correlator = FileIoCorrelator::with_mapper(NtDevicePathMapper::from_pairs(vec![(
            r"\Device\HarddiskVolume3".to_string(),
            "C:".to_string(),
        )]));

        // 1. Requested FILE_OPEN (1 in high byte) with extra_info=0 must not be labeled supersede.
        assert!(
            correlator
                .observe_request(
                    1,
                    1_000,
                    200,
                    Some("powershell.exe".into()),
                    1,
                    fileio_opcode::CREATE,
                    3,
                    0,
                    0,
                    FileIoRecord::Create {
                        irp_ptr: 0x1001,
                        file_object: 0x2001,
                        ttid: Some(1),
                        create_options: (1 << 24) | 0x20,
                        file_attributes: 0x80,
                        share_access: 7,
                        open_path: r"\Device\HarddiskVolume3\Windows\System32\mod.psm1".to_string(),
                    },
                )
                .is_empty()
        );
        assert!(correlator.observe_op_end(0x1001, FILE_SUPERSEDED, 0, false).is_empty());

        // 2. Directory open (FILE_DIRECTORY_FILE) with extra_info=0 must not emit supersede.
        assert!(
            correlator
                .observe_request(
                    2,
                    1_005,
                    200,
                    Some("powershell.exe".into()),
                    1,
                    fileio_opcode::CREATE,
                    3,
                    0,
                    0,
                    FileIoRecord::Create {
                        irp_ptr: 0x1002,
                        file_object: 0x2002,
                        ttid: Some(1),
                        create_options: FILE_DIRECTORY_FILE,
                        file_attributes: 0x10,
                        share_access: 7,
                        open_path: r"\Device\HarddiskVolume3\Windows\System32".to_string(),
                    },
                )
                .is_empty()
        );
        assert!(correlator.observe_op_end(0x1002, FILE_SUPERSEDED, 0, false).is_empty());

        // 3. Non-zero informational NTSTATUS (STATUS_REPARSE = 0x00000104) with extra_info=0 must not emit supersede.
        assert!(
            correlator
                .observe_request(
                    3,
                    1_010,
                    200,
                    Some("powershell.exe".into()),
                    1,
                    fileio_opcode::CREATE,
                    3,
                    0,
                    0,
                    FileIoRecord::Create {
                        irp_ptr: 0x1003,
                        file_object: 0x2003,
                        ttid: Some(1),
                        create_options: 0,
                        file_attributes: 0x80,
                        share_access: 7,
                        open_path: r"\Device\HarddiskVolume3\Windows\System32\reparse.dat".to_string(),
                    },
                )
                .is_empty()
        );
        assert!(correlator.observe_op_end(0x1003, FILE_SUPERSEDED, 0x0000_0104, false).is_empty());

        // 4. Genuine FILE_SUPERSEDE (0 in high byte, non-directory, NTSTATUS=0) emits supersede.
        assert!(
            correlator
                .observe_request(
                    4,
                    1_015,
                    200,
                    Some("powershell.exe".into()),
                    1,
                    fileio_opcode::CREATE,
                    3,
                    0,
                    0,
                    FileIoRecord::Create {
                        irp_ptr: 0x1004,
                        file_object: 0x2004,
                        ttid: Some(1),
                        create_options: 0x20,
                        file_attributes: 0x80,
                        share_access: 7,
                        open_path: r"\Device\HarddiskVolume3\repo\replaced.txt".to_string(),
                    },
                )
                .is_empty()
        );
        let superseded = correlator.observe_op_end(0x1004, FILE_SUPERSEDED, 0, false);
        assert_eq!(superseded.len(), 1);
        assert_eq!(superseded[0].action_name(), "supersede");
        assert_eq!(superseded[0].create_disposition, Some("superseded"));
        assert_eq!(superseded[0].path.as_deref(), Some(r"C:\repo\replaced.txt"));
    }
}
