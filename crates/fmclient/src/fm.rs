// SPDX-License-Identifier: Apache-2.0
// Copyright (c) NVIDIA CORPORATION

use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZero;
use std::os::raw::{c_char, c_uint};
use std::ptr;
use std::time::{Duration, Instant};

use kata_fabric_api::{v1, ViewUnit};

use crate::ffi;
use crate::types;

#[derive(Debug)]
pub enum FmError {
    /// libnvfm could not be loaded or lacks an entry point.
    Library(libloading::Error),
    /// A status libnvfm returned.  Success is not an error, so the code is
    /// never zero.
    Status(NonZero<ffi::FmReturn>),
    /// The address does not fit the SDK's buffer, so the SDK was not called.
    AddressTooLong { len: usize },
    /// A reply with a count beyond its array.  Nothing of the reply is used.
    Reply(types::MalformedReply),
}

impl FmError {
    fn from_return(ret: ffi::FmReturn) -> Result<(), Self> {
        NonZero::new(ret).map_or(Ok(()), |code| Err(Self::Status(code)))
    }
}

impl fmt::Display for FmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = match self {
            Self::Library(e) => return write!(f, "Fabric Manager SDK library: {e}"),
            Self::AddressTooLong { len } => {
                return write!(
                    f,
                    "Fabric Manager address is {len} bytes, at most {} fit",
                    ffi::FM_MAX_STR_LENGTH - 1
                )
            }
            Self::Reply(e) => return write!(f, "Fabric Manager reply: {e}"),
            Self::Status(code) => code.get(),
        };
        let msg = match code {
            ffi::FM_ST_BADPARAM => "a supplied argument is invalid",
            ffi::FM_ST_GENERIC_ERROR => "a generic, unspecified error",
            ffi::FM_ST_NOT_SUPPORTED => "the requested operation/feature not supported",
            ffi::FM_ST_UNINITIALIZED => "object is in undefined state/uninitialized",
            ffi::FM_ST_TIMEOUT => "requested operation timed out",
            ffi::FM_ST_VERSION_MISMATCH => "version mismatch between received and understood API",
            ffi::FM_ST_IN_USE => "resource is in use",
            ffi::FM_ST_NOT_CONFIGURED => "setting not configured",
            ffi::FM_ST_CONNECTION_NOT_VALID => "connection to the FM instance is not valid",
            ffi::FM_ST_NVLINK_ERROR => "NVLink error",
            ffi::FM_ST_RESOURCE_BAD => "referenced resource does not exist",
            ffi::FM_ST_RESOURCE_IN_USE => "referenced resource is already in use",
            ffi::FM_ST_RESOURCE_NOT_IN_USE => "referenced resource is not in use",
            ffi::FM_ST_RESOURCE_EXHAUSTED => "resources exhausted",
            ffi::FM_ST_RESOURCE_NOT_READY => "resource is not ready",
            ffi::FM_ST_PARTITION_EXISTS => "partition already exists",
            ffi::FM_ST_PARTITION_ID_IN_USE => "partition id already in use",
            ffi::FM_ST_PARTITION_ID_NOT_IN_USE => "partition id not found",
            ffi::FM_ST_PARTITION_NAME_IN_USE => "partition name already in use",
            ffi::FM_ST_PARTITION_NAME_NOT_IN_USE => "partition name not found",
            ffi::FM_ST_PARTITION_ID_NAME_MISMATCH => {
                "partition id and name refer to different partitions"
            }
            ffi::FM_ST_NOT_READY => "fabric manager is not ready",
            ffi::FM_ST_RESOURCE_USED_IN_THIS_PARTITION => "resource already used in this partition",
            ffi::FM_ST_RESOURCE_USED_IN_ANOTHER_PARTITION => {
                "resource already used in another partition"
            }
            ffi::FM_ST_PARTITION_MISWIRED_TRUNKS => "partition has miswired trunks",
            ffi::FM_ST_PARTITION_INSUFFICIENT_TRUNKS => "partition has insufficient trunks",
            ffi::FM_ST_PARTITION_MISSING_SWITCHES => "partition has missing switches",
            ffi::FM_ST_PARTITION_NETWORK_CONFIG_ERROR => {
                "partition has network configuration error"
            }
            ffi::FM_ST_PARTITION_ROUTE_PROGRAMMING_ERROR => "partition has route programming error",
            code => return write!(f, "unknown FM error ({})", code),
        };
        write!(f, "{msg} ({code})")
    }
}

impl std::error::Error for FmError {}

/// The SDK, loaded and initialized.  Drop shuts the SDK down.
pub struct FmLib {
    api: ffi::Api,
}

impl FmLib {
    pub fn init() -> Result<Self, FmError> {
        let api = ffi::Api::load(ffi::LIBRARY).map_err(FmError::Library)?;
        // SAFETY: fmLibInit takes no argument and runs once, before any
        // other entry point.
        FmError::from_return(unsafe { (api.fm_lib_init)() })?;
        Ok(Self { api })
    }

    /// The SDK as stand-in entry points, for the tests of this crate.
    #[cfg(test)]
    pub fn with_api(api: ffi::Api) -> Self {
        Self { api }
    }
}

impl Drop for FmLib {
    fn drop(&mut self) {
        // SAFETY: every FmConnection borrows this FmLib, so all handles are
        // disconnected before the shutdown.
        unsafe { (self.api.fm_lib_shutdown)() };
    }
}

/// A connection to Fabric Manager.  The unsafe blocks of the methods rely
/// on three facts: `handle` comes from a successful fmConnect, only Drop
/// disconnects it, and the `'l` borrow keeps the SDK loaded and initialized
/// while it exists.
pub struct FmConnection<'l> {
    api: &'l ffi::Api,
    handle: ffi::FmHandle,
}

pub enum FmAddress<'a> {
    Tcp(&'a str),
    Unix(&'a str),
}

/// The timeout of one connect, in the unit of the SDK's field.
const CONNECT_TIMEOUT_MS: c_uint = 1000;

/// The pause between two connects while Fabric Manager is not up.  The
/// tests retry without the pause.
#[cfg(not(test))]
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(test)]
const RETRY_INTERVAL: Duration = Duration::ZERO;

/// Distinct partition ids in ascending order, at most as many as the SDK's
/// activated list holds.  Only [`PartitionIds::new`] constructs the type, so
/// [`FmConnection::set_activated_partitions`] has no length to check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionIds(Vec<u32>);

impl PartitionIds {
    pub fn new(ids: impl IntoIterator<Item = u32>) -> Result<Self, String> {
        let ids: BTreeSet<u32> = ids.into_iter().collect();
        if ids.len() > ffi::FM_MAX_FABRIC_PARTITIONS {
            return Err(format!(
                "at most {} partition ids, got {}",
                ffi::FM_MAX_FABRIC_PARTITIONS,
                ids.len()
            ));
        }
        Ok(Self(ids.into_iter().collect()))
    }
}

/// The VFs of one partition in the order of its GPUs, so at most as many as
/// a partition holds GPUs.  Only [`VfList::new`] constructs the type, so
/// [`FmConnection::activate_partition_with_vfs`] has no length to check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VfList(Vec<ffi::FmPciDevice>);

impl VfList {
    pub fn new(vfs: Vec<ffi::FmPciDevice>) -> Result<Self, String> {
        if vfs.len() > ffi::FM_MAX_NUM_GPUS {
            return Err(format!(
                "at most {} VFs, got {}",
                ffi::FM_MAX_NUM_GPUS,
                vfs.len()
            ));
        }
        Ok(Self(vfs))
    }
}

impl<'l> FmConnection<'l> {
    /// The connection borrows the SDK, so it cannot outlive the SDK's
    /// initialization.  Retries on FM_ST_CONNECTION_NOT_VALID until
    /// `retry_timeout` elapses.
    pub fn connect(
        lib: &'l FmLib,
        address: FmAddress<'_>,
        retry_timeout: Duration,
    ) -> Result<Self, FmError> {
        let api = &lib.api;
        let (address, address_type) = match address {
            FmAddress::Tcp(s) => (s, ffi::NvFmApiAddrType::Inet),
            FmAddress::Unix(s) => (s, ffi::NvFmApiAddrType::Unix),
        };
        let mut params = ffi::FmConnectParams {
            version: ffi::FmConnectParams::version(),
            address_info: address_info(address)?,
            timeout_ms: CONNECT_TIMEOUT_MS,
            // nv_fm_types.h marks addressIsUnixSocket deprecated in favor of
            // addressType.  Both are set, so a library that reads either
            // field sees the same address type.
            address_is_unix_socket: (address_type == ffi::NvFmApiAddrType::Unix).into(),
            address_type,
        };

        let deadline = Instant::now() + retry_timeout;
        let mut retried = false;

        loop {
            let mut handle: ffi::FmHandle = ptr::null_mut();
            // SAFETY: both pointers are to live locals of this function.
            let ret = unsafe { (api.fm_connect)(&mut params, &mut handle) };
            let Err(e) = FmError::from_return(ret) else {
                return Ok(Self { api, handle });
            };

            if ret != ffi::FM_ST_CONNECTION_NOT_VALID || Instant::now() >= deadline {
                return Err(e);
            }

            if !retried {
                eprintln!("fmclient: waiting for Fabric Manager...");
                retried = true;
            }

            std::thread::sleep(RETRY_INTERVAL);
        }
    }

    pub fn list_partitions(&self) -> Result<v1::PartitionList, FmError> {
        // SAFETY: the struct holds only integers and character arrays, so
        // all-zero is a valid value of it.
        let mut list = unsafe { std::mem::zeroed::<ffi::FmFabricPartitionList>() };
        list.version = ffi::FmFabricPartitionList::version();
        // SAFETY: the handle is connected (see FmConnection).  `list` is a
        // live local with the version the SDK checks.
        FmError::from_return(unsafe {
            (self.api.fm_get_supported_fabric_partitions)(self.handle, &mut list)
        })?;
        types::partition_list(&list).map_err(FmError::Reply)
    }

    pub fn list_unsupported_partitions(&self) -> Result<v1::UnsupportedPartitionList, FmError> {
        // SAFETY: the struct holds only integers, so all-zero is a valid
        // value of it.
        let mut list = unsafe { std::mem::zeroed::<ffi::FmUnsupportedFabricPartitionList>() };
        list.version = ffi::FmUnsupportedFabricPartitionList::version();
        // SAFETY: the handle is connected (see FmConnection).  `list` is a
        // live local with the version the SDK checks.
        FmError::from_return(unsafe {
            (self.api.fm_get_unsupported_fabric_partitions)(self.handle, &mut list)
        })?;
        types::unsupported_partition_list(&list).map_err(FmError::Reply)
    }

    /// The view the plugin is given: both partition lists and the unit.
    pub fn fabric_view(&self, unit: ViewUnit) -> Result<v1::FabricView, FmError> {
        Ok(v1::FabricView {
            partitions: Some(self.list_partitions()?),
            unsupported: Some(self.list_unsupported_partitions()?),
            unit: unit.into(),
        })
    }

    pub fn activate_partition(&self, partition_id: u32) -> Result<(), FmError> {
        // SAFETY: the handle is connected (see FmConnection).
        FmError::from_return(unsafe {
            (self.api.fm_activate_fabric_partition)(self.handle, partition_id)
        })
    }

    /// The SDK takes a mutable pointer, so the list is taken by value.
    pub fn activate_partition_with_vfs(
        &self,
        partition_id: u32,
        mut vfs: VfList,
    ) -> Result<(), FmError> {
        // SAFETY: the handle is connected (see FmConnection).  The pointer
        // and the count describe `vfs.0`, which lives until the call
        // returns.  VfList bounds the count to FM_MAX_NUM_GPUS, so the cast
        // to the SDK's count type loses nothing.
        FmError::from_return(unsafe {
            (self.api.fm_activate_fabric_partition_with_vfs)(
                self.handle,
                partition_id,
                vfs.0.as_mut_ptr(),
                vfs.0.len() as c_uint,
            )
        })
    }

    pub fn deactivate_partition(&self, partition_id: u32) -> Result<(), FmError> {
        // SAFETY: the handle is connected (see FmConnection).
        FmError::from_return(unsafe {
            (self.api.fm_deactivate_fabric_partition)(self.handle, partition_id)
        })
    }

    pub fn set_activated_partitions(&self, ids: &PartitionIds) -> Result<(), FmError> {
        let mut list = activated_list(ids);
        // SAFETY: the handle is connected (see FmConnection).  `list` is a
        // live local with the version the SDK checks.
        FmError::from_return(unsafe {
            (self.api.fm_set_activated_fabric_partitions)(self.handle, &mut list)
        })
    }

    pub fn get_nvlink_failed_devices(&self) -> Result<types::NvlinkFailedDevices, FmError> {
        // SAFETY: the struct holds only integers and character arrays, so
        // all-zero is a valid value of it.
        let mut devices = unsafe { std::mem::zeroed::<ffi::FmNvlinkFailedDevices>() };
        devices.version = ffi::FmNvlinkFailedDevices::version();
        // SAFETY: the handle is connected (see FmConnection).  `devices` is
        // a live local with the version the SDK checks.
        FmError::from_return(unsafe {
            (self.api.fm_get_nvlink_failed_devices)(self.handle, &mut devices)
        })?;
        types::NvlinkFailedDevices::try_from(&devices).map_err(FmError::Reply)
    }
}

/// The address as the SDK's NUL-terminated buffer.  An address that does
/// not fit is an error, because a truncated address could name another host.
fn address_info(address: &str) -> Result<[c_char; ffi::FM_MAX_STR_LENGTH], FmError> {
    let bytes = address.as_bytes();
    if bytes.len() >= ffi::FM_MAX_STR_LENGTH {
        return Err(FmError::AddressTooLong { len: bytes.len() });
    }
    let mut info = [0 as c_char; ffi::FM_MAX_STR_LENGTH];
    // c_char is i8 on x86_64 and u8 on aarch64, so the cast takes the type
    // of the target.
    for (dst, &src) in info.iter_mut().zip(bytes) {
        *dst = src as c_char;
    }
    Ok(info)
}

/// The SDK's activated list for `ids`.  [`PartitionIds`] bounds the count
/// to the array, so every id has a slot.
fn activated_list(ids: &PartitionIds) -> ffi::FmActivatedFabricPartitionList {
    let mut list = ffi::FmActivatedFabricPartitionList {
        version: ffi::FmActivatedFabricPartitionList::version(),
        num_partitions: 0,
        partition_ids: [0; ffi::FM_MAX_FABRIC_PARTITIONS],
    };
    for (slot, &id) in list.partition_ids.iter_mut().zip(&ids.0) {
        *slot = id;
        list.num_partitions += 1;
    }
    list
}

impl Drop for FmConnection<'_> {
    fn drop(&mut self) {
        // SAFETY: the handle is connected (see FmConnection).  Drop runs
        // once, so the handle is disconnected once.
        unsafe { (self.api.fm_disconnect)(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    thread_local! {
        /// fmConnect calls the stubs of this thread received.
        static CONNECTS: Cell<u32> = const { Cell::new(0) };
        /// The partition id, the VFs and the activated ids the stubs of
        /// this thread received.
        static SEEN: RefCell<(u32, Vec<ffi::FmPciDevice>, Vec<u32>)> =
            const { RefCell::new((0, Vec::new(), Vec::new())) };
    }

    fn status(result: Result<impl Sized, FmError>) -> ffi::FmReturn {
        match result {
            Err(FmError::Status(code)) => code.get(),
            Err(e) => panic!("not an SDK status: {e}"),
            Ok(_) => ffi::FM_ST_SUCCESS,
        }
    }

    fn lib(api: ffi::Api) -> FmLib {
        FmLib::with_api(api)
    }

    fn connect(lib: &FmLib, retry_timeout: Duration) -> Result<FmConnection<'_>, FmError> {
        FmConnection::connect(lib, FmAddress::Tcp("127.0.0.1"), retry_timeout)
    }

    extern "C" fn not_valid_twice(
        _: *mut ffi::FmConnectParams,
        _: *mut ffi::FmHandle,
    ) -> ffi::FmReturn {
        CONNECTS.set(CONNECTS.get() + 1);
        match CONNECTS.get() {
            1 | 2 => ffi::FM_ST_CONNECTION_NOT_VALID,
            _ => ffi::FM_ST_SUCCESS,
        }
    }

    extern "C" fn timed_out(_: *mut ffi::FmConnectParams, _: *mut ffi::FmHandle) -> ffi::FmReturn {
        CONNECTS.set(CONNECTS.get() + 1);
        ffi::FM_ST_TIMEOUT
    }

    extern "C" fn never_valid(
        _: *mut ffi::FmConnectParams,
        _: *mut ffi::FmHandle,
    ) -> ffi::FmReturn {
        CONNECTS.set(CONNECTS.get() + 1);
        ffi::FM_ST_CONNECTION_NOT_VALID
    }

    #[test]
    fn connect_retries_while_fabric_manager_is_not_up() {
        let mut api = ffi::Api::stub();
        api.fm_connect = not_valid_twice;
        let lib = lib(api);
        assert!(connect(&lib, Duration::from_secs(60)).is_ok());
        assert_eq!(CONNECTS.get(), 3);
    }

    #[test]
    fn connect_does_not_retry_another_status() {
        let mut api = ffi::Api::stub();
        api.fm_connect = timed_out;
        let lib = lib(api);
        let refused = connect(&lib, Duration::from_secs(60));
        assert_eq!(status(refused), ffi::FM_ST_TIMEOUT);
        assert_eq!(CONNECTS.get(), 1);
    }

    #[test]
    fn connect_gives_up_at_the_deadline() {
        let mut api = ffi::Api::stub();
        api.fm_connect = never_valid;
        let lib = lib(api);
        let late = connect(&lib, Duration::ZERO);
        assert_eq!(status(late), ffi::FM_ST_CONNECTION_NOT_VALID);
        assert_eq!(CONNECTS.get(), 1);
    }

    #[test]
    fn connect_passes_the_address_and_its_type() {
        extern "C" fn checks_params(
            params: *mut ffi::FmConnectParams,
            _: *mut ffi::FmHandle,
        ) -> ffi::FmReturn {
            // SAFETY: connect passes a pointer to its live params.
            let params = unsafe { &*params };
            let unix = params.address_type == ffi::NvFmApiAddrType::Unix
                && params.address_is_unix_socket == 1
                && params.address_info[0] as u8 == b'/';
            let tcp = params.address_type == ffi::NvFmApiAddrType::Inet
                && params.address_is_unix_socket == 0
                && params.address_info[0] as u8 == b'1';
            if (unix || tcp) && params.timeout_ms == CONNECT_TIMEOUT_MS {
                ffi::FM_ST_SUCCESS
            } else {
                ffi::FM_ST_BADPARAM
            }
        }
        let mut api = ffi::Api::stub();
        api.fm_connect = checks_params;
        let lib = lib(api);
        assert!(connect(&lib, Duration::ZERO).is_ok());
        let unix = FmConnection::connect(&lib, FmAddress::Unix("/run/fm.sock"), Duration::ZERO);
        assert!(unix.is_ok());

        let too_long = "x".repeat(ffi::FM_MAX_STR_LENGTH);
        let refused = FmConnection::connect(&lib, FmAddress::Tcp(&too_long), Duration::ZERO);
        assert!(matches!(refused, Err(FmError::AddressTooLong { .. })));
    }

    extern "C" fn two_partitions(
        _: ffi::FmHandle,
        list: *mut ffi::FmFabricPartitionList,
    ) -> ffi::FmReturn {
        // SAFETY: list_partitions passes a pointer to its live list.
        let list = unsafe { &mut *list };
        if list.version != ffi::FmFabricPartitionList::version() {
            return ffi::FM_ST_VERSION_MISMATCH;
        }
        list.num_partitions = 2;
        list.max_num_partitions = 15;
        list.partition_info[0].partition_id = 4;
        list.partition_info[0].is_active = 1;
        list.partition_info[0].num_gpus = 2;
        list.partition_info[1].partition_id = 9;
        ffi::FM_ST_SUCCESS
    }

    extern "C" fn one_unsupported(
        _: ffi::FmHandle,
        list: *mut ffi::FmUnsupportedFabricPartitionList,
    ) -> ffi::FmReturn {
        // SAFETY: list_unsupported_partitions passes a pointer to its live
        // list.
        let list = unsafe { &mut *list };
        if list.version != ffi::FmUnsupportedFabricPartitionList::version() {
            return ffi::FM_ST_VERSION_MISMATCH;
        }
        list.num_partitions = 1;
        list.partition_info[0].partition_id = 6;
        ffi::FM_ST_SUCCESS
    }

    extern "C" fn not_ready<T>(_: ffi::FmHandle, _: *mut T) -> ffi::FmReturn {
        ffi::FM_ST_NOT_READY
    }

    #[test]
    fn the_view_holds_both_lists_and_the_unit() {
        let mut api = ffi::Api::stub();
        api.fm_get_supported_fabric_partitions = two_partitions;
        api.fm_get_unsupported_fabric_partitions = one_unsupported;
        let lib = lib(api);
        let conn = connect(&lib, Duration::ZERO).unwrap();
        let view = conn.fabric_view(ViewUnit::Gpu).unwrap();
        assert_eq!(view.unit(), ViewUnit::Gpu);
        let partitions = view.partitions.unwrap();
        assert_eq!(partitions.max_num_partitions, 15);
        let ids: Vec<(u32, bool, usize)> = partitions
            .partition_info
            .iter()
            .map(|p| (p.partition_id, p.is_active, p.gpu_info.len()))
            .collect();
        assert_eq!(ids, [(4, true, 2), (9, false, 0)]);
        let unsupported = view.unsupported.unwrap();
        assert_eq!(unsupported.partition_info.len(), 1);
        assert_eq!(unsupported.partition_info[0].partition_id, 6);
        let view = conn.fabric_view(ViewUnit::Partition).unwrap();
        assert_eq!(view.unit(), ViewUnit::Partition);
    }

    #[test]
    fn a_list_the_sdk_refuses_is_no_view() {
        let mut api = ffi::Api::stub();
        api.fm_get_unsupported_fabric_partitions = not_ready;
        let lib = lib(api);
        let conn = connect(&lib, Duration::ZERO).unwrap();
        assert!(conn.list_partitions().is_ok());
        assert_eq!(
            status(conn.list_unsupported_partitions()),
            ffi::FM_ST_NOT_READY
        );
        assert_eq!(
            status(conn.fabric_view(ViewUnit::Gpu)),
            ffi::FM_ST_NOT_READY
        );

        let mut api = ffi::Api::stub();
        api.fm_get_supported_fabric_partitions = not_ready;
        api.fm_get_nvlink_failed_devices = not_ready;
        let lib = FmLib { api };
        let conn = connect(&lib, Duration::ZERO).unwrap();
        assert_eq!(status(conn.list_partitions()), ffi::FM_ST_NOT_READY);
        assert_eq!(
            status(conn.fabric_view(ViewUnit::Gpu)),
            ffi::FM_ST_NOT_READY
        );
        assert_eq!(
            status(conn.get_nvlink_failed_devices()),
            ffi::FM_ST_NOT_READY
        );
    }

    extern "C" fn one_failed_gpu(
        _: ffi::FmHandle,
        devices: *mut ffi::FmNvlinkFailedDevices,
    ) -> ffi::FmReturn {
        // SAFETY: get_nvlink_failed_devices passes a pointer to its live
        // struct.
        let devices = unsafe { &mut *devices };
        devices.num_gpus = 1;
        devices.gpu_info[0].num_ports = 1;
        devices.gpu_info[0].port_num[0] = 5;
        ffi::FM_ST_SUCCESS
    }

    #[test]
    fn nvlink_failures_are_read_from_the_reply() {
        let mut api = ffi::Api::stub();
        api.fm_get_nvlink_failed_devices = one_failed_gpu;
        let lib = lib(api);
        let conn = connect(&lib, Duration::ZERO).unwrap();
        let failed = conn.get_nvlink_failed_devices().unwrap();
        assert_eq!(failed.gpu_info.len(), 1);
        assert_eq!(failed.gpu_info[0].port_num, [5]);
        assert!(failed.switch_info.is_empty());
    }

    extern "C" fn see_partition(_: ffi::FmHandle, id: u32) -> ffi::FmReturn {
        SEEN.with_borrow_mut(|seen| seen.0 = id);
        ffi::FM_ST_SUCCESS
    }

    extern "C" fn in_use(_: ffi::FmHandle, _: u32) -> ffi::FmReturn {
        ffi::FM_ST_RESOURCE_IN_USE
    }

    extern "C" fn see_vfs(
        _: ffi::FmHandle,
        id: u32,
        vfs: *mut ffi::FmPciDevice,
        count: u32,
    ) -> ffi::FmReturn {
        // SAFETY: activate_partition_with_vfs passes the pointer and the
        // length of one live Vec.
        let vfs = unsafe { std::slice::from_raw_parts(vfs, count as usize) };
        SEEN.with_borrow_mut(|seen| {
            seen.0 = id;
            seen.1 = vfs.to_vec();
        });
        ffi::FM_ST_SUCCESS
    }

    extern "C" fn see_activated(
        _: ffi::FmHandle,
        list: *mut ffi::FmActivatedFabricPartitionList,
    ) -> ffi::FmReturn {
        // SAFETY: set_activated_partitions passes a pointer to its live
        // list.
        let list = unsafe { &*list };
        if list.version != ffi::FmActivatedFabricPartitionList::version() {
            return ffi::FM_ST_VERSION_MISMATCH;
        }
        SEEN.with_borrow_mut(|seen| {
            seen.2 = list.partition_ids[..list.num_partitions as usize].to_vec()
        });
        ffi::FM_ST_SUCCESS
    }

    #[test]
    fn each_change_reaches_the_sdk_with_its_arguments() {
        let mut api = ffi::Api::stub();
        api.fm_activate_fabric_partition = see_partition;
        api.fm_deactivate_fabric_partition = see_partition;
        api.fm_activate_fabric_partition_with_vfs = see_vfs;
        api.fm_set_activated_fabric_partitions = see_activated;
        let lib = lib(api);
        let conn = connect(&lib, Duration::ZERO).unwrap();

        conn.activate_partition(3).unwrap();
        assert_eq!(SEEN.with_borrow(|seen| seen.0), 3);
        conn.deactivate_partition(5).unwrap();
        assert_eq!(SEEN.with_borrow(|seen| seen.0), 5);

        let vfs = vec![
            ffi::FmPciDevice {
                domain: 0,
                bus: 0x1a,
                device: 0,
                function: 4,
            },
            ffi::FmPciDevice {
                domain: 1,
                bus: 0xff,
                device: 0x1f,
                function: 7,
            },
        ];
        conn.activate_partition_with_vfs(7, VfList::new(vfs.clone()).unwrap())
            .unwrap();
        assert_eq!(SEEN.with_borrow(|seen| (seen.0, seen.1.clone())), (7, vfs));

        let ids = PartitionIds::new([9, 2, 9]).unwrap();
        conn.set_activated_partitions(&ids).unwrap();
        assert_eq!(SEEN.with_borrow(|seen| seen.2.clone()), [2, 9]);
    }

    #[test]
    fn a_change_the_sdk_refuses_is_its_status() {
        let mut api = ffi::Api::stub();
        api.fm_activate_fabric_partition = in_use;
        api.fm_deactivate_fabric_partition = in_use;
        api.fm_activate_fabric_partition_with_vfs = {
            extern "C" fn bad(
                _: ffi::FmHandle,
                _: u32,
                _: *mut ffi::FmPciDevice,
                _: u32,
            ) -> ffi::FmReturn {
                ffi::FM_ST_NOT_SUPPORTED
            }
            bad
        };
        api.fm_set_activated_fabric_partitions = not_ready;
        let lib = lib(api);
        let conn = connect(&lib, Duration::ZERO).unwrap();
        assert_eq!(
            status(conn.activate_partition(1)),
            ffi::FM_ST_RESOURCE_IN_USE
        );
        assert_eq!(
            status(conn.deactivate_partition(1)),
            ffi::FM_ST_RESOURCE_IN_USE
        );
        assert_eq!(
            status(conn.activate_partition_with_vfs(1, VfList::new(Vec::new()).unwrap())),
            ffi::FM_ST_NOT_SUPPORTED
        );
        let ids = PartitionIds::new([1]).unwrap();
        assert_eq!(
            status(conn.set_activated_partitions(&ids)),
            ffi::FM_ST_NOT_READY
        );
    }

    #[test]
    fn an_address_that_does_not_fit_is_refused() {
        let info = address_info("127.0.0.1").unwrap();
        assert_eq!(info[0] as u8, b'1');
        assert_eq!(info[9], 0);
        let longest = "x".repeat(ffi::FM_MAX_STR_LENGTH - 1);
        assert!(address_info(&longest).is_ok());
        let too_long = "x".repeat(ffi::FM_MAX_STR_LENGTH);
        let refused = address_info(&too_long).unwrap_err();
        assert!(matches!(refused, FmError::AddressTooLong { len: 256 }));
        assert_eq!(
            refused.to_string(),
            "Fabric Manager address is 256 bytes, at most 255 fit"
        );
    }

    #[test]
    fn an_activated_list_that_does_not_fit_is_refused() {
        let max = ffi::FM_MAX_FABRIC_PARTITIONS as u32;
        let full = PartitionIds::new((0..max).rev()).unwrap();
        let list = activated_list(&full);
        assert_eq!(list.version, ffi::FmActivatedFabricPartitionList::version());
        assert_eq!(list.num_partitions, max);
        assert_eq!(list.partition_ids.to_vec(), (0..max).collect::<Vec<_>>());
        assert_eq!(
            PartitionIds::new(0..=max),
            Err("at most 64 partition ids, got 65".to_owned())
        );

        let few = activated_list(&PartitionIds::new([3, 1, 3]).unwrap());
        assert_eq!(few.num_partitions, 2);
        assert_eq!(few.partition_ids[..3], [1, 3, 0]);
    }

    #[test]
    fn a_vf_list_longer_than_a_partition_is_refused() {
        let vf = ffi::FmPciDevice {
            domain: 0,
            bus: 0,
            device: 0,
            function: 0,
        };
        assert!(VfList::new(vec![vf.clone(); ffi::FM_MAX_NUM_GPUS]).is_ok());
        assert_eq!(
            VfList::new(vec![vf; ffi::FM_MAX_NUM_GPUS + 1]),
            Err("at most 16 VFs, got 17".to_owned())
        );
    }

    #[test]
    fn a_malformed_reply_is_an_error_and_not_a_shorter_view() {
        extern "C" fn too_many(
            _: ffi::FmHandle,
            list: *mut ffi::FmFabricPartitionList,
        ) -> ffi::FmReturn {
            // SAFETY: list_partitions passes a pointer to its live list.
            let list = unsafe { &mut *list };
            list.num_partitions = ffi::FM_MAX_FABRIC_PARTITIONS as u32 + 1;
            ffi::FM_ST_SUCCESS
        }
        let mut api = ffi::Api::stub();
        api.fm_get_supported_fabric_partitions = too_many;
        let lib = lib(api);
        let conn = connect(&lib, Duration::ZERO).unwrap();
        let refused = conn.list_partitions().unwrap_err();
        assert!(matches!(refused, FmError::Reply(_)), "{refused}");
        assert_eq!(
            refused.to_string(),
            "Fabric Manager reply: numPartitions is 65, the array holds 64"
        );
        assert!(matches!(
            conn.fabric_view(ViewUnit::Gpu),
            Err(FmError::Reply(_))
        ));
    }

    #[test]
    fn a_missing_library_names_the_sdk() {
        let Err(e) = ffi::Api::load("libnvfm-not-installed.so.1") else {
            panic!("a library that does not exist loaded");
        };
        let text = FmError::Library(e).to_string();
        assert!(text.starts_with("Fabric Manager SDK library: "), "{text}");
    }

    #[test]
    fn every_sdk_status_has_its_own_text() {
        assert!(FmError::from_return(ffi::FM_ST_SUCCESS).is_ok());
        let mut texts = BTreeSet::new();
        for code in ffi::FM_ST_PARTITION_ROUTE_PROGRAMMING_ERROR..=ffi::FM_ST_BADPARAM {
            let text = FmError::from_return(code).unwrap_err().to_string();
            assert!(text.ends_with(&format!(" ({code})")), "{text}");
            assert!(!text.starts_with("unknown"), "{text}");
            texts.insert(text);
        }
        assert_eq!(texts.len(), 29);
        assert_eq!(
            FmError::from_return(ffi::FM_ST_BADPARAM)
                .unwrap_err()
                .to_string(),
            "a supplied argument is invalid (-1)"
        );
        assert_eq!(
            FmError::from_return(-99).unwrap_err().to_string(),
            "unknown FM error (-99)"
        );
    }
}
