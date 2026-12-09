use crate::dds::key::KeyHash;
use crate::dds::qos::policy::{
    History, HistoryQosKind, Ownership, OwnershipStrength, ResourceLimits, LENGTH_UNLIMITED,
};
use crate::dds::sample::{InstanceStateKind, SampleInfo};
use crate::message::submessage::element::{
    InlineQos, SequenceNumber, SerializedPayload, StatusInfoFlag, Timestamp,
};
use crate::structure::GUID;
use alloc::collections::{BTreeMap, BTreeSet};
use bimap::BiMap;
use log::{debug, info, warn};
use thiserror::Error;

#[derive(Error, Debug)]
pub(crate) enum AddChangeErr {
    #[error("add_change blocked: {0}")]
    WouldBlock(String),
}

/// The type of the serialized payload in a DATA submessage.
///
/// This can be determined by the flags in the DATA submessage:
/// `Data` if the DATA flag is set and the KEY flag is not set,
/// `Key` if the DATA flag is not set and the KEY flag is set,
/// and `Empty` otherwise.
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum PayloadKind {
    Data,
    Key,
    Empty,
}

/// The purpose of the DATA submessage.
#[derive(PartialEq, Eq, Clone, Copy)]
pub enum DataMsgKind {
    /// Contains Data in the SerializedPayload.
    Data,
    /// Contains STATUS_INFO in the InlineQoS.
    StateUpdate,
    /// Contains Data in the SerializedPayload and STATUS_INFO in the InlineQoS.
    DataStateUpdate,
}

#[derive(PartialEq, Eq, Clone)]
pub struct CacheChange {
    kind: ChangeKind,
    pub writer_guid: GUID,
    pub sequence_number: SequenceNumber,
    pub timestamp: Timestamp,
    data_value: Option<SerializedPayload>,
    pub payload_kind: PayloadKind,
    pub inline_qos: Option<InlineQos>,
    // In DDS, the value of the fields
    // labeled as ‘key’ within the data
    // uniquely identify each data-
    // object.
    pub instance_handle: InstanceHandle,
    pub is_read: bool,
}

impl CacheChange {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        kind: ChangeKind,
        writer_guid: GUID,
        sequence_number: SequenceNumber,
        timestamp: Timestamp,
        data_value: Option<SerializedPayload>,
        payload_kind: PayloadKind,
        inline_qos: Option<InlineQos>,
        instance_handle: InstanceHandle,
    ) -> Self {
        Self {
            kind,
            writer_guid,
            sequence_number,
            timestamp,
            data_value,
            payload_kind,
            inline_qos,
            instance_handle,
            is_read: false,
        }
    }

    pub fn data_value(&self) -> Option<&SerializedPayload> {
        self.data_value.as_ref()
    }
}

#[derive(PartialEq, Eq, Clone)]
pub struct CacheChangeIng {
    kind: ChangeKind,
    pub writer_guid: GUID,
    pub sequence_number: SequenceNumber,
    pub timestamp: Timestamp,
    data_value: Option<SerializedPayload>,
    pub payload_kind: PayloadKind,
    inline_qos: Option<InlineQos>,
    pub key_hash: Option<KeyHash>,
}

impl CacheChangeIng {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        kind: ChangeKind,
        writer_guid: GUID,
        sequence_number: SequenceNumber,
        timestamp: Timestamp,
        data_value: Option<SerializedPayload>,
        payload_kind: PayloadKind,
        inline_qos: Option<InlineQos>,
        key_hash: Option<KeyHash>,
    ) -> Self {
        Self {
            kind,
            writer_guid,
            sequence_number,
            timestamp,
            data_value,
            payload_kind,
            inline_qos,
            key_hash,
        }
    }
    pub fn data_value(&self) -> Option<&SerializedPayload> {
        self.data_value.as_ref()
    }
    pub fn gen_cache_change(self, instance_handle: InstanceHandle) -> CacheChange {
        CacheChange::new(
            self.kind,
            self.writer_guid,
            self.sequence_number,
            self.timestamp,
            self.data_value,
            self.payload_kind,
            self.inline_qos,
            instance_handle,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Copy)]
pub enum ChangeForReaderStatusKind {
    Unsent,
    Unacknowledged,
    Requested,
    Acknowledged,
    Underway,
}

#[derive(Clone, Debug, Copy)]
pub enum ChangeFromWriterStatusKind {
    Lost,
    Missing,
    Received,
    _Uuknown,
}

#[derive(Clone, Debug)]
pub struct ChangeForReader {
    pub seq_num: SequenceNumber,
    pub status: ChangeForReaderStatusKind,
    pub is_relevant: bool,
}

impl ChangeForReader {
    pub fn new(
        seq_num: SequenceNumber,
        status: ChangeForReaderStatusKind,
        is_relevant: bool,
    ) -> Self {
        Self {
            seq_num,
            status,
            is_relevant,
        }
    }
}

#[derive(Clone)]
pub struct ChangeFromWriter {
    pub _seq_num: SequenceNumber,
    pub _is_relevant: bool,
    pub status: ChangeFromWriterStatusKind,
}

impl ChangeFromWriter {
    pub fn new(
        seq_num: SequenceNumber,
        status: ChangeFromWriterStatusKind,
        _is_relevant: bool,
    ) -> Self {
        Self {
            _seq_num: seq_num,
            status,
            _is_relevant,
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy, PartialOrd, Ord)]
pub enum ChangeKind {
    Alive,
    _AliveFiltered,
    _NotAlive,
    _NotAliveDisposed,
    _NotAliveUnregistered,
}

/// The identifier of the instance.
#[derive(PartialEq, Eq, Clone, Copy, PartialOrd, Ord, Debug, Hash)]
pub struct InstanceHandle {
    instance_id: u32,
}
impl InstanceHandle {
    // DDS v1.4 spec, 2.2.2.5.3.16 read_next_instance
    // > The special value HANDLE_NIL is guaranteed to be ‘less than’ any valid instance_handle.
    pub const HANDLE_NIL: Self = Self {
        instance_id: u32::MIN,
    };
    // Umber DDS specific. for instance of no_key writer/reader
    // if KeyHash is KeyHash::ZERO use HANDLE_NO_KEY
    pub const HANDLE_NO_KEY: Self = Self { instance_id: 1 };
    // Umber DDS specific. for instance of keyed writer/reader
    // if KeyHash is KeyHash::ZERO or threr is no Data use HANDLE_NO_DATA
    pub const HANDLE_NO_DATA: Self = Self { instance_id: 2 };
    /// return valid InstanceHandle
    ///
    /// id must more than u32::MIN
    pub(crate) fn new(id: u32) -> Self {
        assert!(id > Self::HANDLE_NIL.instance_id);
        assert_ne!(id, Self::HANDLE_NO_KEY.instance_id);
        assert_ne!(id, Self::HANDLE_NO_DATA.instance_id);
        Self { instance_id: id }
    }
}
impl core::fmt::Display for InstanceHandle {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "InstanceHandle {{ {} }}", self.instance_id)
    }
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct HCKey {
    pub guid: GUID,
    pub seq_num: SequenceNumber,
}
impl HCKey {
    pub fn new(guid: GUID, seq_num: SequenceNumber) -> Self {
        Self { guid, seq_num }
    }
}
impl PartialOrd for HCKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HCKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.seq_num
            .cmp(&other.seq_num)
            .then_with(|| self.guid.cmp(&other.guid))
    }
}

impl core::fmt::Display for HCKey {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "HCKey {{ {}, seq_num: {} }}", self.guid, self.seq_num.0)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HistoryCacheType {
    Reader,
    Writer,
    Dummy,
}
impl core::fmt::Display for HistoryCacheType {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            HistoryCacheType::Dummy => write!(f, "Dummy"),
            HistoryCacheType::Writer => write!(f, "Writer"),
            HistoryCacheType::Reader => write!(f, "Reader"),
        }
    }
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum WriterInstanceStateKind {
    Alive,
    Disposed,
    Unregistered,
    UnregisteredDisposed,
}

struct WtierInstanceInfo {
    owner_ship: Ownership,
    owner_ship_strength: OwnershipStrength,
    instance_state: WriterInstanceStateKind,
}

pub(crate) struct HistoryCache {
    pub changes: BTreeMap<HCKey, CacheChange>,
    pub instance_handle2key_ts: BTreeMap<InstanceHandle, Vec<HCKey>>,
    ts2key: Vec<HCKey>,
    kind2key: BTreeMap<ChangeKind, BTreeSet<HCKey>>,
    hc_type: HistoryCacheType,
    /// only use type Writer
    /// rtps 2.3 spec, 8.4.1.1 Example Behavior assumes
    /// that a `DataWriter` can access the correnponded RTPS Writer directly.
    /// In this implementation, that assumption does not hold:
    /// the `DataWriter` and the RTPS Writer are decoupled.
    /// The `unprocessed_seqnum` is buffer used to pass
    /// the `SequenceNumber` values of newly added changes from the `DataWriter` to the RTPS Writer.
    unprocessed_seqnum: BTreeMap<InstanceHandle, BTreeSet<SequenceNumber>>,
    /// only use type Reader
    /// Used to notify the Reader that Change has already been taken by the DataReader.
    /// The Reader uses this information to remove unnecessary cache_state entries held by the WriterProxy.
    taken_key: BTreeSet<HCKey>,
    /// only use type Reader
    ready_key: BTreeSet<HCKey>,
    pub last_added: BTreeMap<GUID, Timestamp>,
    min_seq_num: Option<SequenceNumber>,
    max_seq_num: Option<SequenceNumber>,
    next_ih: u32,
    /// Currently, even when an instance transitions to the `NotAlive` state, it is not removed
    /// from `keyhash_instancehandle`, which consumes the `max_instance` limit.
    /// This is necessary to keep track of `no_writers_generation_count` and `disposed_generation_count`.
    ///
    /// This issue can be resolved by introducing `not_alive_keyhash_instancehandle`: when an instance
    /// transitions to `NotAlive`, its entry is removed from `keyhash_instancehandle` and registered
    /// in `not_alive_keyhash_instancehandle` instead.
    keyhash_instancehandle: BiMap<KeyHash, InstanceHandle>,
    instance_state: BTreeMap<InstanceHandle, InstanceState>,
    // only use type Reader
    remote_writer_instance_state: BTreeMap<InstanceHandle, BTreeMap<GUID, WtierInstanceInfo>>,
}

#[derive(Clone, Copy)]
struct InstanceState {
    state: InstanceStateKind,
    viewed: bool,
    disposed_generation_count: i32,
    no_writers_generation_count: i32,
}

impl InstanceState {
    fn new() -> Self {
        Self {
            state: InstanceStateKind::Alive,
            viewed: false,
            disposed_generation_count: 0,
            no_writers_generation_count: 0,
        }
    }
}

// life cycle of CacheChange on WriterCache
// BestEffort
// after sending, removed
//
// Reliable
//  Durability::Volatile
//      after acked_by_all, removed
//  Durability::TransientLocal
//      after acked_by_all, removed except lastest change that already acked_by_all

impl HistoryCache {
    pub fn new(hc_type: HistoryCacheType) -> Self {
        Self {
            changes: BTreeMap::new(),
            instance_handle2key_ts: BTreeMap::new(),
            ts2key: Vec::new(),
            kind2key: BTreeMap::new(),
            last_added: BTreeMap::new(),
            hc_type,
            unprocessed_seqnum: BTreeMap::new(),
            taken_key: BTreeSet::new(),
            ready_key: BTreeSet::new(),
            min_seq_num: None,
            max_seq_num: None,
            next_ih: 0x10,
            keyhash_instancehandle: BiMap::new(),
            instance_state: BTreeMap::new(),
            remote_writer_instance_state: BTreeMap::new(),
        }
    }
    pub fn key_hash2instance_handle(&mut self, keyhash: KeyHash) -> Option<InstanceHandle> {
        assert_eq!(self.hc_type, HistoryCacheType::Writer);
        self.keyhash_instancehandle.get_by_left(&keyhash).copied()
    }

    /// Checks whether the specified Writer is registered as the sender of the target instance, and retrieves the corresponding `InstanceHandle`.
    ///
    /// **Returns**
    /// - `Some(InstanceHandle)` if the Writer with the specified GUID is registered as the sender of the instance associated with the specified KeyHash.
    /// - `None` if the target instance is registered in the `HistoryCache` but the specified Writer is not registered as its sender (or if the instance does not exist).
    pub fn key_hashw2instance_handle(
        &mut self,
        keyhash: KeyHash,
        writer_guid: GUID,
    ) -> Option<InstanceHandle> {
        assert_eq!(self.hc_type, HistoryCacheType::Reader);
        if let Some(instance_handle) = self.keyhash_instancehandle.get_by_left(&keyhash) {
            if let Some(v) = self.remote_writer_instance_state.get(instance_handle) {
                return v.get(&writer_guid).map(|_wi| *instance_handle);
            }
        }
        None
    }
    pub fn writer_register_instance(
        &mut self,
        keyhash: KeyHash,
        resource_limits: ResourceLimits,
        is_keyed: bool,
    ) -> InstanceHandle {
        assert_eq!(self.hc_type, HistoryCacheType::Writer);
        if let Some(ih) = self.keyhash_instancehandle.get_by_left(&keyhash) {
            *ih
        } else {
            let max_instance = resource_limits.max_instance as usize;
            let instance_num = self.keyhash_instancehandle.len();
            if instance_num + 1 > max_instance {
                unimplemented!("reached ResourceLimits.max_instance");
            }

            let ih = if is_keyed {
                InstanceHandle::new(self.next_ih)
            } else {
                InstanceHandle::HANDLE_NO_KEY
            };
            self.keyhash_instancehandle.insert(keyhash, ih);
            debug!("writer_register_instance: {}", ih);
            self.instance_state.insert(ih, InstanceState::new());
            self.next_ih += 1;
            ih
        }
    }
    pub fn reader_register_instance(
        &mut self,
        keyhash: KeyHash,
        instance_state: WriterInstanceStateKind,
        writer_guid: GUID,
        owner_ship: Ownership,
        owner_ship_strength: OwnershipStrength,
        resource_limits: ResourceLimits,
        is_keyed: bool,
    ) -> InstanceHandle {
        assert_eq!(self.hc_type, HistoryCacheType::Reader);
        let ih = if let Some(ih) = self.keyhash_instancehandle.get_by_left(&keyhash) {
            *ih
        } else {
            let max_instance = resource_limits.max_instance as usize;
            let instance_num = self.keyhash_instancehandle.len();
            if instance_num + 1 > max_instance {
                unimplemented!("reached ResourceLimits.max_instance");
            }
            if is_keyed {
                let h = InstanceHandle::new(self.next_ih);
                self.next_ih += 1;
                h
            } else {
                InstanceHandle::HANDLE_NO_KEY
            }
        };
        self.keyhash_instancehandle.insert(keyhash, ih);
        debug!("reader_register_instance: {}", ih);
        self.instance_state
            .entry(ih)
            .or_insert_with(InstanceState::new);

        let wi = WtierInstanceInfo {
            owner_ship,
            owner_ship_strength,
            instance_state,
        };
        match self.remote_writer_instance_state.get_mut(&ih) {
            Some(v) => {
                if v.get(&writer_guid).is_none() {
                    v.insert(writer_guid, wi);
                }
            }
            None => {
                let mut map = BTreeMap::new();
                map.insert(writer_guid, wi);
                self.remote_writer_instance_state.insert(ih, map);
            }
        }
        info!(
            "HistoryCache register (Writer, InstanceHandle)\n\tWriter: {}\n\t{}",
            writer_guid, ih
        );
        ih
    }
    pub fn is_alive_remote_writer_instance(
        &self,
        writer_guid: GUID,
        instance_handle: InstanceHandle,
    ) -> bool {
        assert_eq!(self.hc_type, HistoryCacheType::Reader);
        if let Some(v) = self.remote_writer_instance_state.get(&instance_handle) {
            match v.get(&writer_guid) {
                Some(wi) => wi.instance_state == WriterInstanceStateKind::Alive,
                None => false,
            }
        } else {
            false
        }
    }
    pub fn is_alive_local_instance(&self, instance_handle: InstanceHandle) -> bool {
        assert_eq!(self.hc_type, HistoryCacheType::Writer);
        if let Some(&state) = self.instance_state.get(&instance_handle) {
            state.state == InstanceStateKind::Alive
        } else {
            false
        }
    }
    fn is_owner(&self, writer_guid: GUID, instance_handle: InstanceHandle) -> bool {
        assert_eq!(self.hc_type, HistoryCacheType::Reader);
        if let Some(v) = self.remote_writer_instance_state.get(&instance_handle) {
            let mut most_strong = OwnershipStrength(i32::MIN);
            let mut target_strength = None;
            for (&wguid, wi) in v {
                if wguid == writer_guid {
                    if wi.owner_ship == Ownership::Shared {
                        return true;
                    }
                    match wi.instance_state {
                        WriterInstanceStateKind::Alive | WriterInstanceStateKind::Disposed => {
                            target_strength = Some(wi.owner_ship_strength);
                            most_strong = core::cmp::max(wi.owner_ship_strength, most_strong);
                        }
                        WriterInstanceStateKind::Unregistered
                        | WriterInstanceStateKind::UnregisteredDisposed => return false,
                    }
                } else {
                    if wi.instance_state == WriterInstanceStateKind::Alive
                        || wi.instance_state == WriterInstanceStateKind::Disposed
                    {
                        most_strong = core::cmp::max(wi.owner_ship_strength, most_strong);
                    }
                }
            }
            if let Some(ts) = target_strength {
                return ts == most_strong;
            } else {
                return false;
            }
        }
        false
    }
    pub fn remove_writer(&mut self, writer_guid: GUID) {
        assert_eq!(self.hc_type, HistoryCacheType::Reader);
        for (&ih, v) in self.remote_writer_instance_state.iter_mut() {
            v.remove(&writer_guid);
            if v.is_empty() {
                if let Some(is) = self.instance_state.get_mut(&ih) {
                    is.state = InstanceStateKind::NotAliveNoWriters
                } else {
                    unreachable!();
                }
            }
        }
    }
    pub fn add_empty_change(&mut self, guid: GUID) {
        self.last_added.insert(
            guid,
            Timestamp::now().expect("failed to get Timestamp::now()"),
        );
    }
    pub fn ih2kh(&self, instance_handle: InstanceHandle) -> Option<KeyHash> {
        self.keyhash_instancehandle
            .get_by_right(&instance_handle)
            .copied()
    }
    pub fn add_change(
        &mut self,
        change: CacheChange,
        is_reliable: bool,
        resource_limits: ResourceLimits,
        history: History,
        data_msg_kind: DataMsgKind,
    ) -> Result<(), AddChangeErr> {
        let seq_num = change.sequence_number;
        let key = HCKey::new(change.writer_guid, seq_num);
        let ih = change.instance_handle;
        if self.hc_type == HistoryCacheType::Reader {
            let is_owner_first = self.is_owner(change.writer_guid, ih);
            let mut owner_ship = None;
            if let Some(wiv) = self.remote_writer_instance_state.get_mut(&ih) {
                if let Some(wi) = wiv.get_mut(&change.writer_guid) {
                    owner_ship = Some(wi.owner_ship);
                    if data_msg_kind == DataMsgKind::Data
                        || (data_msg_kind == DataMsgKind::DataStateUpdate
                            && change.inline_qos.and_then(|iq| iq.status_info).map_or(
                                false,
                                |si| {
                                    !si.contains(StatusInfoFlag::Disposed)
                                        && !si.contains(StatusInfoFlag::Unregistered)
                                },
                            ))
                    {
                        self.update_remote_instance_state(
                            ih,
                            WriterInstanceStateKind::Alive,
                            change.writer_guid,
                            owner_ship.unwrap(),
                            is_owner_first,
                        );
                    } else {
                        if let Some(iq) = change.inline_qos {
                            if let Some(si) = iq.status_info {
                                if si.contains(StatusInfoFlag::Disposed)
                                    && si.contains(StatusInfoFlag::Unregistered)
                                {
                                    self.update_remote_instance_state(
                                        ih,
                                        WriterInstanceStateKind::UnregisteredDisposed,
                                        change.writer_guid,
                                        owner_ship.unwrap(),
                                        is_owner_first,
                                    );
                                } else if si.contains(StatusInfoFlag::Disposed) {
                                    self.update_remote_instance_state(
                                        ih,
                                        WriterInstanceStateKind::Disposed,
                                        change.writer_guid,
                                        owner_ship.unwrap(),
                                        is_owner_first,
                                    );
                                } else if si.contains(StatusInfoFlag::Unregistered) {
                                    self.update_remote_instance_state(
                                        ih,
                                        WriterInstanceStateKind::Unregistered,
                                        change.writer_guid,
                                        owner_ship.unwrap(),
                                        is_owner_first,
                                    );
                                }
                            } else {
                                warn!(
                                        "received non data data_msg, but not contains inline_qos.status_info: {:?}", seq_num
                                    );
                            }
                        } else {
                            warn!("received non data data_msg, but not contains inline_qos");
                        }
                    }
                }
            }
            if let Some(os) = owner_ship {
                if os == Ownership::Exclusive && !is_owner_first {
                    // not owner, do nothing
                    debug!(
                        "added change {} from non owner writer {}",
                        change.sequence_number.0, change.writer_guid
                    );
                    return Ok(());
                }
            } else {
                unreachable!(
                    "attempt add_change to HistoryCache unkown instance\n\tWriter: {}\n\t{}",
                    change.writer_guid, ih
                );
            }
        }
        assert_ne!(ih, InstanceHandle::HANDLE_NIL);
        if let Some(c) = self.changes.get(&key) {
            if c.data_value == change.data_value {
                match self.hc_type {
                    HistoryCacheType::Reader => {
                        // use builtin-Endpoint
                        self.last_added.insert(key.guid, change.timestamp);
                        Ok(())
                    }
                    HistoryCacheType::Writer => {
                        // use builtin-Endpoint
                        self.last_added.insert(key.guid, change.timestamp);
                        self.unprocessed_seqnum
                            .entry(ih)
                            .or_default()
                            .insert(seq_num);
                        Ok(())
                    }
                    HistoryCacheType::Dummy => unreachable!(),
                }
                // Err(AddChangeErr::AlreadyExist)
            } else {
                // maybe unreachable?
                let sp_exist = &c.data_value.as_ref().unwrap().value;
                let sp_added = &change.data_value.as_ref().unwrap().value;
                unreachable!("attempt to add change with known key({}), but different contents. exist: '{:?}', added: '{:?}'", key, sp_exist, sp_added);
                /*
                self.last_added.insert(key.guid, change.timestamp);
                self.changes.insert(key, change);
                Ok(())
                */
            }
        } else {
            macro_rules! handle_resource_limits {
                ($oldest_key:ident) => {
                    match self.hc_type {
                        HistoryCacheType::Writer => {
                            if is_reliable {
                                // block until some change removed from self
                                // if block here, nobody can access self.
                                return Err(AddChangeErr::WouldBlock(
                                    "resource_limits.max_samples reached".to_string(),
                                ));
                            } else {
                                // remove oldest sample
                                warn!("BestEffort Writer HistoryCache reached ResourceLimits, remove {:?}", $oldest_key);
                                self.remove_change(&$oldest_key, false);
                            }
                        }
                        HistoryCacheType::Reader => {
                            if is_reliable {
                                // discard change
                                return Ok(());
                            } else {
                                // remove oldest sample
                                warn!(
                                "BestEffort Reader HistoryCache reached ResourceLimits, remove {:?}",
                                $oldest_key
                            );
                                self.remove_change(&$oldest_key, false);
                            }
                        }
                        HistoryCacheType::Dummy => unreachable!(),
                    }
                };
            }
            let max_samples = resource_limits.max_samples;
            let max_samples_per_instance = resource_limits.max_samples_per_instanse;
            if let Some(instance_ts2key) = self.instance_handle2key_ts.get(&ih) {
                if max_samples_per_instance != LENGTH_UNLIMITED
                    && instance_ts2key.len() + 1 > max_samples_per_instance as usize
                {
                    // reach ResourceLimits.max_samples_per_instance
                    let oldest_key = instance_ts2key[0];
                    handle_resource_limits!(oldest_key);
                }
            }
            if max_samples != LENGTH_UNLIMITED && self.changes.len() + 1 > max_samples as usize {
                // reach ResourceLimits.max_samples
                // DDS v1.4 spec, 2.2.3.19 RESOURCE_LIMITS
                // The behavior in this case depends on the setting for the RELIABILITY QoS.
                // If reliability is BEST_EFFORT then the Service is allowed to drop samples.
                // If the reliability is RELIABLE, the Service will block the DataWriter or
                // discard the sample at the DataReader 28 in order not to lose existing samples.
                let oldest_key = self.ts2key[0];
                handle_resource_limits!(oldest_key);
            }
            self.last_added.insert(key.guid, change.timestamp);
            self.instance_handle2key_ts.entry(ih).or_default().push(key);
            self.kind2key.entry(change.kind).or_default().insert(key);
            self.changes.insert(key, change);
            self.ts2key.push(key);
            debug!("add change with {} to {} HistoryCache", key, self.hc_type);
            if let HistoryCacheType::Reader = self.hc_type {
                if history.kind == HistoryQosKind::KeepLast {
                    // DDS 1.4 sepc, 2.2.3.18 HISTORY
                    // > If the kind is set to KEEP_LAST, then the Service will only attempt to keep the latest values of the instance and discard the older ones.↲
                    //
                    // Umber DDS do not implement instance.
                    // So, `instance = Topic` in this implementation.
                    //
                    // keep the hdepth largest keys and delete the rest
                    let hdepth = history.depth;
                    let todo_delete: Vec<HCKey> = self
                        .instance_handle2key_ts
                        .get(&ih)
                        .expect("failed get HCKey correnpond to InstanceHandle")
                        .iter()
                        .rev()
                        .skip(hdepth as usize)
                        .cloned()
                        .collect();
                    todo_delete.iter().for_each(|key| {
                        debug!("remove change with {} from {} HistoryCache due to HistoryQosKind::KeepLast", key, self.hc_type);
                        self.remove_change(key, false);
                    });
                }
            }
            if let HistoryCacheType::Writer = self.hc_type {
                debug!(
                    "add change with {} to unprocessed_seqnum in {} HistoryCache",
                    key, self.hc_type
                );
                self.unprocessed_seqnum
                    .entry(ih)
                    .or_default()
                    .insert(seq_num);
            }
            Ok(())
        }
    }

    pub fn get_unprocessed(&mut self) -> BTreeMap<InstanceHandle, BTreeSet<SequenceNumber>> {
        if let HistoryCacheType::Writer = self.hc_type {
            core::mem::take(&mut self.unprocessed_seqnum)
        } else {
            unreachable!();
        }
    }

    /// for BestEffort Reader
    /// Returns the keys of Changes taken from the DataReader
    pub fn get_taken(&mut self) -> BTreeSet<HCKey> {
        if let HistoryCacheType::Reader = self.hc_type {
            core::mem::take(&mut self.taken_key)
        } else {
            unreachable!();
        }
    }

    /// for Reliable Reader
    /// Returns the keys of Changes taken from the DataReader
    /// that were received from the Writer identified by guid,
    /// whose SequenceNumber is less than seq_num.
    pub fn get_taken_less_than(&mut self, guid: GUID, seq_num: SequenceNumber) -> Vec<HCKey> {
        if let HistoryCacheType::Reader = self.hc_type {
            let mut res = Vec::new();
            self.taken_key.retain(|k| {
                if k.guid == guid && k.seq_num < seq_num {
                    res.push(*k);
                    false
                } else {
                    true
                }
            });
            res
        } else {
            unreachable!();
        }
    }

    pub fn get_change(&self, guid: GUID, seq_num: SequenceNumber) -> Option<&CacheChange> {
        self.changes.get(&HCKey::new(guid, seq_num))
    }

    /// get the Timestamp of the last Change added to the HistoryCache from the Writer with the specified `writer_guid`.
    pub fn get_last_added_ts(&self, writer_guid: GUID) -> Option<&Timestamp> {
        self.last_added.get(&writer_guid)
    }

    pub fn flush(&mut self) -> bool {
        // set all change to ready
        if let HistoryCacheType::Reader = self.hc_type {
            let mut is_flushed = false;
            for key in self.changes.keys() {
                self.ready_key.insert(*key);
                is_flushed = true;
            }
            is_flushed
        } else {
            unreachable!();
        }
    }

    pub(crate) fn mark_change_read(&mut self, key: &HCKey) {
        assert_eq!(self.hc_type, HistoryCacheType::Reader);
        debug!("mark_change_read: {}", key);
        if let Some(change) = self.changes.get_mut(key) {
            change.is_read = true;
        } else {
            unreachable!("attempt to mark_change_read to unkown CacheChange: {}", key);
        }
    }

    pub(crate) fn update_remote_instance_view_state(
        &mut self,
        instance_handle: InstanceHandle,
        viewed: bool,
    ) {
        assert_eq!(self.hc_type, HistoryCacheType::Reader);
        debug!(
            "update_remote_instance_view_state: {:?}, {}",
            instance_handle, viewed
        );
        if let Some(is) = self.instance_state.get_mut(&instance_handle) {
            is.viewed = viewed;
        }
    }

    fn update_remote_instance_state(
        &mut self,
        instance_handle: InstanceHandle,
        w_instance_state: WriterInstanceStateKind,
        writer_guid: GUID,
        owner_ship: Ownership,
        is_owner: bool,
    ) {
        assert_eq!(self.hc_type, HistoryCacheType::Reader);
        debug!(
            "update_remote_instance_state: {:?}, {:?}",
            instance_handle, w_instance_state
        );

        // update writer insatnce state
        if let Some(v) = self.remote_writer_instance_state.get_mut(&instance_handle) {
            if let Some(wi) = v.get_mut(&writer_guid) {
                wi.instance_state = w_instance_state;
            } else {
                unreachable!("attempt to udpate state of unkown writer");
            }
        } else {
            unreachable!("attempt to udpate state of unkown instance");
        }

        // update instance state
        if !(owner_ship == Ownership::Exclusive && !is_owner) {
            if let Some(is) = self.instance_state.get_mut(&instance_handle) {
                match is.state {
                    InstanceStateKind::Alive => match w_instance_state {
                        WriterInstanceStateKind::Alive => (),
                        WriterInstanceStateKind::Disposed
                        | WriterInstanceStateKind::UnregisteredDisposed => {
                            debug!(
                                "update_remote_instance_state: {:?}, {:?}, Alive to Disposed",
                                instance_handle, w_instance_state
                            );
                            is.state = InstanceStateKind::NotAliveDisposed;
                        }
                        WriterInstanceStateKind::Unregistered => {
                            if let Some(wiv) =
                                self.remote_writer_instance_state.get(&instance_handle)
                            {
                                let mut instance_alive = false;
                                for wi in wiv.values() {
                                    if wi.instance_state == WriterInstanceStateKind::Alive {
                                        instance_alive = true;
                                    }
                                }
                                if !instance_alive {
                                    debug!(
                                        "update_remote_instance_state: {:?}, {:?}, Alive to NoWriters",
                                        instance_handle, w_instance_state
                                    );
                                    is.state = InstanceStateKind::NotAliveNoWriters;
                                }
                            } else {
                                unreachable!();
                            }
                        }
                    },
                    InstanceStateKind::NotAliveDisposed => match w_instance_state {
                        WriterInstanceStateKind::Alive => {
                            debug!(
                                "update_remote_instance_state: {:?}, {:?}, Disposed to Alive",
                                instance_handle, w_instance_state
                            );
                            is.state = InstanceStateKind::Alive;
                            is.disposed_generation_count += 1;
                            is.viewed = false;
                        }
                        WriterInstanceStateKind::Disposed
                        | WriterInstanceStateKind::Unregistered
                        | WriterInstanceStateKind::UnregisteredDisposed => (),
                    },
                    InstanceStateKind::NotAliveNoWriters => match w_instance_state {
                        WriterInstanceStateKind::Alive => {
                            debug!(
                                "update_remote_instance_state: {:?}, {:?}, NoWriters to Alive",
                                instance_handle, w_instance_state
                            );
                            is.state = InstanceStateKind::Alive;
                            is.no_writers_generation_count += 1;
                            is.viewed = false;
                        }
                        WriterInstanceStateKind::Disposed
                        | WriterInstanceStateKind::UnregisteredDisposed => {
                            debug!(
                                "update_remote_instance_state: {:?}, {:?}, NoWriters to Disposed",
                                instance_handle, w_instance_state
                            );
                            is.state = InstanceStateKind::NotAliveDisposed;
                        }
                        WriterInstanceStateKind::Unregistered => (),
                    },
                }
            }
        } else {
            // do nothing
        }
    }

    pub(crate) fn update_local_instance_state(
        &mut self,
        instance_handle: InstanceHandle,
        instance_state: InstanceStateKind,
    ) {
        assert_eq!(self.hc_type, HistoryCacheType::Writer);
        debug!(
            "update_local_instance_state: {:?}, {:?}",
            instance_handle, instance_state
        );
        if let Some(is) = self.instance_state.get_mut(&instance_handle) {
            is.state = instance_state;
        } else {
            // only reache here the Writer is no_key
            self.instance_state
                .insert(instance_handle, InstanceState::new());
        }
    }

    pub(crate) fn change2sample_info(&self, change: &CacheChange) -> SampleInfo {
        if let Some(is) = self.instance_state.get(&change.instance_handle) {
            SampleInfo::new(
                change.is_read,
                is.viewed,
                is.state,
                change.data_value.is_some(),
                change.timestamp,
                change.instance_handle,
                is.disposed_generation_count,
                is.no_writers_generation_count,
            )
        } else {
            unreachable!()
        }
    }

    pub fn get_ready_changes(&self) -> (Vec<HCKey>, Vec<&CacheChange>) {
        if let Some(keys) = self.kind2key.get(&ChangeKind::Alive) {
            let mut res: Vec<(HCKey, &CacheChange)> = keys
                .iter()
                .filter(|k| self.ready_key.contains(k))
                .map(|k| (*k, self.changes.get(k).unwrap_or_else(|| panic!("Access to HistoryCache changes occurs for keys included in kind2key but not in changes: {}", k))))
                .collect();
            res.sort_by_key(|(key, _cache)| *key);
            res.into_iter().unzip()
        } else {
            (Vec::new(), Vec::new())
        }
    }

    pub fn get_ready_instance_changes(
        &self,
        instance_handle: InstanceHandle,
    ) -> (Vec<HCKey>, Vec<&CacheChange>) {
        if let Some(keys) = self.kind2key.get(&ChangeKind::Alive) {
            let mut res: Vec<(HCKey, &CacheChange)> = keys
                .iter()
                .filter(|k| self.ready_key.contains(k))
                .map(|k| (*k, self.changes.get(k).unwrap_or_else(|| panic!("Access to HistoryCache changes occurs for keys included in kind2key but not in changes: {}", k))))
                .filter(|(_k, c)| c.instance_handle == instance_handle)
                .collect();
            res.sort_by_key(|(key, _cache)| *key);
            res.into_iter().unzip()
        } else {
            (Vec::new(), Vec::new())
        }
    }

    /*
    pub fn get_alive_changes(&self) -> (Vec<HCKey>, Vec<&CacheChange>) {
        /*
        self.changes
            .iter()
            .filter(|(_k, c)| c.kind == ChangeKind::Alive)
            .map(|(k, c)| (*k, c))
            .collect()
        */
        if let Some(keys) = self.kind2key.get(&ChangeKind::Alive) {
            keys.iter()
                .map(|k| (k, self.changes.get(k).unwrap()))
                .collect()
        } else {
            (Vec::new(), Vec::new())
        }
    }
    */
    fn unprocessed_contains(&self, key: &HCKey) -> bool {
        let ih = self.changes.get(key).unwrap().instance_handle;
        if let Some(v) = self.unprocessed_seqnum.get(&ih) {
            v.contains(&key.seq_num)
        } else {
            false
        }
    }
    pub fn remove_change_from_writer(&mut self, guid: &GUID) {
        if let HistoryCacheType::Reader = self.hc_type {
            let todo_remove: Vec<HCKey> = self
                .changes
                .keys()
                .filter(|k| k.guid == *guid)
                .cloned()
                .collect();
            todo_remove.iter().for_each(|k| {
                self.remove_change(k, false);
                match self.hc_type {
                    HistoryCacheType::Writer => {
                        let ih = self.changes.get(k).unwrap().instance_handle;
                        if let Some(v) = self.unprocessed_seqnum.get_mut(&ih) {
                            v.remove(&k.seq_num);
                        }
                    }
                    HistoryCacheType::Reader => {
                        self.taken_key.remove(k);
                        self.ready_key.remove(k);
                    }
                    HistoryCacheType::Dummy => unreachable!(),
                }
                for keys in self.kind2key.values_mut() {
                    keys.remove(k);
                }
            });
        }
    }

    pub fn remove_change_if_exist(&mut self, key: &HCKey) {
        if self.changes.contains_key(key) {
            self.remove_change(key, false);
        }
    }

    ///taken: Used exclusively by the Reader's HistoryCache. It does not affect behavior in any other context. Indicates whether this method has been called via a DataReader::take call.
    pub fn remove_change(&mut self, key: &HCKey, taken: bool) {
        if self.unprocessed_contains(key) {
            return;
        }
        if let Some(c) = self.changes.remove(key) {
            debug!(
                "remove change with {} from {} HistoryCache",
                key, self.hc_type
            );
            let ih = c.instance_handle;
            if let HistoryCacheType::Reader = self.hc_type {
                if taken {
                    self.taken_key.insert(*key);
                }
                self.ready_key.remove(key);
            }
            if let Some(v) = self.kind2key.get_mut(&c.kind) {
                if !v.remove(key) {
                    warn!(
                        "attempt to remove change with {} from {} HistoryCache::kind2key but not found",
                        key, self.hc_type
                    );
                }
            }
            if let Some(idx) = self
                .instance_handle2key_ts
                .get(&ih)
                .expect("failed get HCKey correnpond to InstanceHandle")
                .iter()
                .position(|k| k == key)
            {
                self.instance_handle2key_ts
                    .get_mut(&ih)
                    .unwrap()
                    .remove(idx);
            } else {
                warn!(
                    "attempt to remove change with {} from {} HistoryCache::ts2key but not found",
                    key, self.hc_type
                );
            }
        } else {
            warn!(
                "attempt to remove nox-existent change with {} from {} HistoryCache",
                key, self.hc_type
            );
        }
        if let Some(idx) = self.ts2key.iter().position(|k| k == key) {
            self.ts2key.remove(idx);
        } else {
            warn!(
                "attempt to remove change with {} from {} HistoryCache::ts2key but not found",
                key, self.hc_type
            );
        }
        self.min_seq_num = None;
        self.max_seq_num = None;
    }
    pub fn get_seq_num_min(&self) -> SequenceNumber {
        let mut min = SequenceNumber::MAX;
        for k in self.changes.keys() {
            if k.seq_num < min && !self.unprocessed_contains(k) {
                min = k.seq_num;
            }
        }
        if min == SequenceNumber::MAX {
            SequenceNumber(0)
        } else {
            min
        }
    }
    pub fn get_seq_num_max(&self) -> SequenceNumber {
        let mut max = SequenceNumber::MIN;
        for k in self.changes.keys() {
            if k.seq_num > max && !self.unprocessed_contains(k) {
                max = k.seq_num;
            }
        }
        if max == SequenceNumber::MIN {
            SequenceNumber(0)
        } else {
            max
        }
    }

    fn _update_change_state(&mut self, key: &HCKey, kind: ChangeKind) {
        if let Some(todo_update) = self.changes.get_mut(key) {
            todo_update.kind = kind;
        }
    }
}
