use crate::dds::{
    key::{DdsData, KeyHash},
    publisher::Publisher,
    qos::{
        policy::{LivelinessQosKind, ReliabilityQosKind},
        DataWriterQosPolicies,
    },
    sample::InstanceStateKind,
    topic::Topic,
};
use crate::message::message_receiver::DataKey;
use crate::message::submessage::element::{
    InlineQos, ParameterList, RepresentationIdentifier, SequenceNumber, SerializedPayload,
    StatusInfoFlag, Timestamp,
};
use crate::rtps::{
    cache::{
        AddChangeErr, CacheChange, ChangeKind, DataMsgKind, HistoryCache, InstanceHandle,
        PayloadKind,
    },
    writer::*,
};
use crate::structure::{EntityKind, GUID};
use alloc::sync::Arc;
use awkernel_sync::rwlock::RwLock;
use core::marker::PhantomData;
use core::time::Duration as CoreDuration;
use enumflags2::BitFlags;
use log::{error, info, trace, warn};
use mio_extras::channel as mio_channel;
use mio_v06::{event::Evented, Poll, PollOpt, Ready, Token};
use speedy::{Endianness, Writable};
use std::io;

/// DDS DataWriter
#[allow(dead_code)]
pub struct DataWriter<W: Writable<Endianness> + DdsData> {
    data_phantom: PhantomData<W>,
    writer_guid: GUID,
    qos: DataWriterQosPolicies,
    topic: Topic,
    publisher: Publisher,
    is_keyed: bool,
    whc: Arc<RwLock<HistoryCache>>,
    // last_change_sequence_numberは本来はWriter::new_change()でのCacheChangeの作成時に使用するRTPS Writerのメンバ
    // 本実装ではDataWrtierとRTPS Writerが別スレッドに配置されるため、DataWriterはRTPS Writerのnew_changeを叩けない。
    // そのため、DataWriterがlast_change_sequence_numberを保持している。
    last_change_sequence_number: SequenceNumber,
    // my_guid: GUID, // In RustDDS, DataWriter has guid to drop corresponding RTPSWriter
    // I implement guid for DataWriter when need.
    writer_command_sender: mio_channel::SyncSender<WriterCmd>,
    writer_state_receiver: mio_channel::Receiver<DataWriterStatusChanged>,
    drop_entity_sender: mio_channel::Sender<GUID>,
}

impl<W: Writable<Endianness> + DdsData> DataWriter<W> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        writer_command_sender: mio_channel::SyncSender<WriterCmd>,
        writer_guid: GUID,
        qos: DataWriterQosPolicies,
        topic: Topic,
        publisher: Publisher,
        whc: Arc<RwLock<HistoryCache>>,
        writer_state_receiver: mio_channel::Receiver<DataWriterStatusChanged>,
        drop_entity_sender: mio_channel::Sender<GUID>,
    ) -> Self {
        if writer_guid.entity_id.is_builtin() {
            info!(
                "created new builtin DataWriter with Topic ({}, {})",
                topic.name(),
                topic.type_desc()
            );
        } else {
            info!(
                "created new DataWriter with Topic ({}, {})",
                topic.name(),
                topic.type_desc()
            );
        }
        Self {
            data_phantom: PhantomData::<W>,
            writer_guid,
            qos,
            topic,
            publisher,
            is_keyed: W::is_with_key(),
            whc,
            last_change_sequence_number: SequenceNumber(0),
            writer_command_sender,
            writer_state_receiver,
            drop_entity_sender,
        }
    }
    pub fn get_qos(&self) -> DataWriterQosPolicies {
        self.qos.clone()
    }
    pub fn set_qos(&mut self, qos: DataWriterQosPolicies) {
        self.qos = qos;
    }

    fn key_hash2instance_handle(&mut self, key_hash: Option<KeyHash>) -> InstanceHandle {
        if self.is_keyed {
            if let Some(kh) = key_hash {
                let mut w = self.whc.write();
                w.key_hash2instance_handle(kh)
                    .unwrap_or(w.writer_register_instance(
                        kh,
                        self.qos.resource_limits(),
                        self.is_keyed,
                    ))
            } else {
                InstanceHandle::HANDLE_NO_DATA
            }
        } else {
            InstanceHandle::HANDLE_NO_KEY
        }
    }

    /// publish data for matching DataReader
    pub fn write(&mut self, data: &W) {
        let ts = Timestamp::now().expect("failed to get Timestamp::now()");
        let key_hash = data.gen_key();
        let ih = self.key_hash2instance_handle(key_hash);
        {
            let mut w = self.whc.write();
            if !w.is_alive_local_instance(ih) {
                w.update_local_instance_state(ih, InstanceStateKind::Alive);
            }
        }
        let serialized_payload =
            SerializedPayload::new_from_cdr_data(data, RepresentationIdentifier::CDR_LE);
        self.writer_data_to_hc(
            ts,
            Some(serialized_payload),
            PayloadKind::Data,
            ih,
            true,
            None,
            DataMsgKind::Data,
        );
    }

    /// + data: specifies the instance to unregister. Provide the data associated with the target instance.
    pub fn unregister_instance(&mut self, data: W) {
        if !self.is_keyed {
            error!("no_key DataWriter::dispose() called");
            return;
        }
        let kh = data.gen_key().unwrap();
        let ih = self.key_hash2instance_handle(Some(kh));
        {
            let mut w = self.whc.write();
            w.update_local_instance_state(ih, InstanceStateKind::NotAliveNoWriters);
        }
        let ts = Timestamp::now().expect("failed to get Timestamp::now()");
        let mut inline_qos = InlineQos::empty();
        inline_qos.key_hash = Some(kh);
        let mut si = BitFlags::<StatusInfoFlag>::empty();
        si |= StatusInfoFlag::Unregistered;
        // RTPS v2.3 spec, 8.7.2.2.7 WRITER_DATA_LIFECYCLE
        // If autodispose_unregistered_instances is enabled, Data Messages that unregister an instance must also
        // dispose it. This restricts the allowable values of the DisposedFlag and UnregisteredFlag flags.
        if self
            .qos
            .writer_data_lifecycle()
            .autodispose_unregistered_instance
        {
            si |= StatusInfoFlag::Disposed;
        }
        inline_qos.status_info = Some(si);
        let param_list = inline_qos.as_parameter_list();
        self.writer_data_to_hc(
            ts,
            None,
            PayloadKind::Empty,
            ih,
            true,
            Some(param_list),
            DataMsgKind::StateUpdate,
        );
    }

    /// + data: specifies the instance to dispose. Provide the data associated with the target instance.
    pub fn dispose(&mut self, data: W) {
        if !self.is_keyed {
            error!("no_key DataWriter::dispose() called");
            return;
        }
        let kh = data.gen_key().unwrap();
        let ih = self.key_hash2instance_handle(Some(kh));
        {
            self.whc
                .write()
                .update_local_instance_state(ih, InstanceStateKind::NotAliveDisposed);
        }
        let ts = Timestamp::now().expect("failed to get Timestamp::now()");
        let mut inline_qos = InlineQos::empty();
        inline_qos.key_hash = Some(kh);
        let mut si = BitFlags::<StatusInfoFlag>::empty();
        si |= StatusInfoFlag::Disposed;
        inline_qos.status_info = Some(si);
        let param_list = inline_qos.as_parameter_list();
        self.writer_data_to_hc(
            ts,
            None,
            PayloadKind::Empty,
            ih,
            true,
            Some(param_list),
            DataMsgKind::StateUpdate,
        );
    }

    /// + inc_seq_num: whether the seq_num needs to be incremented.
    pub(crate) fn write_builtin_data(&mut self, data: &W, inc_seq_num: bool) {
        let ts = Timestamp::now().expect("failed to get Timestamp::now()");
        let key_hash = data.gen_key();
        let ih = self.key_hash2instance_handle(key_hash);
        let serialized_payload =
            SerializedPayload::new_from_cdr_data(data, RepresentationIdentifier::PL_CDR_LE);
        self.writer_data_to_hc(
            ts,
            Some(serialized_payload),
            PayloadKind::Data,
            ih,
            inc_seq_num,
            None,
            DataMsgKind::Data,
        );
    }

    /// + inc_seq_num: whether the seq_num needs to be incremented.
    pub(crate) fn write_serialized_builtin_data(
        &mut self,
        data: SerializedPayload,
        key_hash: Option<KeyHash>,
        inc_seq_num: bool,
    ) {
        let ts = Timestamp::now().expect("failed to get Timestamp::now()");
        let ih = self.key_hash2instance_handle(key_hash);
        self.writer_data_to_hc(
            ts,
            Some(data),
            PayloadKind::Data,
            ih,
            inc_seq_num,
            None,
            DataMsgKind::Data,
        );
    }

    pub(crate) fn write_data_ud(&mut self, guid: GUID) {
        let ts = Timestamp::now().expect("failed to get Timestamp::now()");
        let mut inline_qos = InlineQos::empty();
        let mut si = BitFlags::<StatusInfoFlag>::empty();
        si |= StatusInfoFlag::Unregistered;
        si |= StatusInfoFlag::Disposed;
        inline_qos.status_info = Some(si);
        let param_list = inline_qos.as_parameter_list();
        let mut data_key = DataKey::empty();
        if guid.entity_id.entity_kind() == EntityKind::PARTICIPANT_BUILT_IN {
            data_key.participant_guid = Some(guid);
        } else {
            data_key.endpoint_guid = Some(guid);
        }
        let serialized_payload =
            SerializedPayload::new_from_cdr_data(&data_key, RepresentationIdentifier::PL_CDR_LE);
        info!("write DATA [UD] of {}", guid);
        self.writer_data_to_hc(
            ts,
            Some(serialized_payload),
            PayloadKind::Key,
            InstanceHandle::HANDLE_NO_DATA,
            true,
            Some(param_list),
            DataMsgKind::StateUpdate,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn writer_data_to_hc(
        &mut self,
        ts: Timestamp,
        serialized_payload: Option<SerializedPayload>,
        payload_kind: PayloadKind,
        instance_handle: InstanceHandle,
        inc_seq_num: bool,
        inline_qos: Option<ParameterList>,
        data_msg_kind: DataMsgKind,
    ) {
        if inc_seq_num {
            self.last_change_sequence_number += SequenceNumber(1);
        } else if self.last_change_sequence_number == SequenceNumber(0) {
            self.last_change_sequence_number = SequenceNumber(1);
        }

        let a_change = CacheChange::new(
            ChangeKind::Alive,
            self.writer_guid,
            self.last_change_sequence_number,
            ts,
            serialized_payload,
            payload_kind,
            inline_qos.and_then(|i| InlineQos::from_parameter_list(&i).ok()),
            instance_handle,
        );
        loop {
            let write_res = self.whc.write().add_change(
                a_change.clone(),
                self.is_reliable(),
                self.qos.resource_limits(),
                self.qos.history(),
                data_msg_kind,
            );
            match write_res {
                Ok(_) => {
                    if !self.writer_guid.entity_id.is_builtin() {
                        info!(
                            "DataWriter write data to Topic ({}, {})",
                            self.topic.name(),
                            self.topic.type_desc()
                        );
                    }
                    trace!(
                        "DataWriter add change to HistoryCache: seq_num: {}\n\tWriter: {}",
                        self.last_change_sequence_number.0,
                        self.writer_guid
                    );
                    self.writer_command_sender
                        .send(WriterCmd::WriteData)
                        .expect("failed to send WriterCmd via channel 'writer_command_sender'");
                    break;
                }
                Err(AddChangeErr::WouldBlock(t)) => {
                    warn!(
                        "DataWriter blocked to add change to HistoryCache: {}",
                        AddChangeErr::WouldBlock(t)
                    );
                    std::thread::sleep(CoreDuration::from_millis(200));
                }
            }
        }
    }

    /// assert liveliness of the DataWriter manually
    ///
    /// DDS 1.4 spec, 2.2.2.4.2.22 assert_liveliness
    /// > This operation need only be used if the LIVELINESS setting is either MANUAL_BY_PARTICIPANT or MANUAL_BY_TOPIC. Otherwise, it has no effect.
    pub fn assert_liveliness(&self) {
        match self.qos.liveliness().kind {
            LivelinessQosKind::Automatic => {
                warn!("DataWriter::assert_liveliness called but LivelinessQosKind is Automatic")
            }
            LivelinessQosKind::ManualByTopic | LivelinessQosKind::ManualByParticipant => {
                let writer_cmd = WriterCmd::AssertLiveliness;
                self.writer_command_sender
                    .send(writer_cmd)
                    .expect("failed to send WriterCmd via channel 'writer_command_sender'");
            }
        }
    }

    /// get DataWriterStatusChanged
    ///
    /// This method is non_blocking, so if failed to get DataReaderStatusChanged, this method returns Err.
    /// DataReader implement mio::Evented, so you can gegister DataReader to mio v0.6's Poll.
    /// Poll DataReader, to ensure get DataWriterStatusChanged.
    pub fn try_recv(&self) -> Result<DataWriterStatusChanged, std::sync::mpsc::TryRecvError> {
        self.writer_state_receiver.try_recv()
    }

    fn is_reliable(&self) -> bool {
        match self.qos.reliability().kind {
            ReliabilityQosKind::Reliable => true,
            ReliabilityQosKind::BestEffort => false,
        }
    }

    /// Retrieves the key value associated with a given `InstanceHandle`.
    ///
    /// In DDS, an `InstanceHandle` uniquely identifies a specific instance of a Topic
    /// (distinguished by its unique key values). This method allows you to look up the
    /// actual key data (represented as a `KeyHolder`) that corresponds to a previously
    /// registered or known handle.
    ///
    /// # Arguments
    ///
    /// * `handle` - The `InstanceHandle` identifying the specific topic instance.
    ///
    /// # Returns
    ///
    /// * `Some(W::KeyHolder)` - The generated struct containing the extracted `#[key]` fields
    ///   if the handle is recognized and currently managed by this `DataWriter`.
    ///   For types without keys, this returns the unit type `()`.
    /// * `None` - If the provided `InstanceHandle` is `HANDLE_NIL`, or does not
    ///   correspond to any active instance known to this `DataWriter`.
    pub fn get_key_value(_handle: InstanceHandle) -> Option<W::KeyHolder> {
        todo!();
    }
}

impl<W: Writable<Endianness> + DdsData> Drop for DataWriter<W> {
    fn drop(&mut self) {
        if self.writer_guid.entity_id.is_builtin() {
            return;
        }
        if let Err(e) = self.drop_entity_sender.send(self.writer_guid) {
            warn!(
                "failed send drop_entity_sender: {}\n\tDataWriter: {}",
                e, self.writer_guid
            );
        }
    }
}

impl<W: Writable<Endianness> + DdsData> Evented for DataWriter<W> {
    fn register(
        &self,
        poll: &Poll,
        token: Token,
        interests: Ready,
        opts: PollOpt,
    ) -> io::Result<()> {
        self.writer_state_receiver
            .register(poll, token, interests, opts)
    }
    fn reregister(
        &self,
        poll: &Poll,
        token: Token,
        interests: Ready,
        opts: PollOpt,
    ) -> io::Result<()> {
        self.writer_state_receiver
            .reregister(poll, token, interests, opts)
    }
    fn deregister(&self, poll: &Poll) -> io::Result<()> {
        self.writer_state_receiver.deregister(poll)
    }
}
