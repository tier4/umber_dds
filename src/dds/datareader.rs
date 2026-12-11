use crate::dds::{
    qos::DataReaderQosPolicies,
    sample::{DataSample, SampleInfo},
    subscriber::Subscriber,
    topic::Topic,
};
use crate::message::submessage::element::RepresentationIdentifier;
use crate::rtps::{
    cache::{CacheChange, HistoryCache, InstanceHandle},
    reader::DataReaderStatusChanged,
};
use crate::structure::GUID;
use crate::DdsData;
use alloc::sync::Arc;
use awkernel_sync::rwlock::RwLock;
use core::marker::PhantomData;
use log::{error, info, warn};
use mio_extras::channel as mio_channel;
use mio_v06::{event::Evented, Poll, PollOpt, Ready, Token};
use speedy::{Endianness, Readable};
use std::io;

/// DDS DataReader
pub struct DataReader<R: for<'a> Readable<'a, Endianness> + DdsData> {
    data_phantom: PhantomData<R>,
    _reader_guid: GUID,
    _qos: DataReaderQosPolicies,
    topic: Topic,
    _subscriber: Subscriber,
    rhc: Arc<RwLock<HistoryCache>>,
    reader_state_receiver: mio_channel::Receiver<DataReaderStatusChanged>,
    drop_entity_sender: mio_channel::Sender<GUID>,
}

impl<R: for<'a> Readable<'a, Endianness> + DdsData> DataReader<R> {
    pub(crate) fn new(
        reader_guid: GUID,
        qos: DataReaderQosPolicies,
        topic: Topic,
        subscriber: Subscriber,
        rhc: Arc<RwLock<HistoryCache>>,
        reader_state_receiver: mio_channel::Receiver<DataReaderStatusChanged>,
        drop_entity_sender: mio_channel::Sender<GUID>,
    ) -> Self {
        if reader_guid.entity_id.is_builtin() {
            info!(
                "created new builtin DataReader with Topic ({}, {})",
                topic.name(),
                topic.type_desc()
            );
        } else {
            info!(
                "created new DataReader with Topic ({}, {})",
                topic.name(),
                topic.type_desc()
            );
        }
        DataReader {
            data_phantom: PhantomData::<R>,
            _reader_guid: reader_guid,
            _qos: qos,
            topic,
            _subscriber: subscriber,
            rhc,
            reader_state_receiver,
            drop_entity_sender,
        }
    }

    /// get available data received from DataWriter
    ///
    /// this function may return empty Vec.
    /// DataReader implement mio::Evented, so you can gegister DataReader to mio v0.6's Poll.
    /// poll DataReader, to ensure taking data.
    ///
    /// The (i+1)-th element of the return value of this method is newer than the i-th element.
    ///
    /// When History QoS is set to KeepLast: depth N, this method returns an Vec with a maximum length of N elements.
    pub fn take(&self) -> Vec<DataSample<R>> {
        info!(
            "DataReader::take() from Topic ({}, {})",
            self.topic.name(),
            self.topic.type_desc()
        );
        let mut hc = self.rhc.write();
        let (keys, changes) = hc.get_ready_changes();
        let sample_infos = changes
            .iter()
            .map(|change| hc.change2sample_info(change))
            .collect();
        let samples = self.deserialize_changes(changes, &sample_infos);
        for si in sample_infos {
            if si.valid_data {
                hc.update_remote_instance_view_state(si.instance_handle, true);
            }
        }
        for key in keys.iter() {
            hc.remove_change(key, true);
        }
        samples
    }

    pub fn read(&self) -> Vec<DataSample<R>> {
        info!(
            "DataReader::read() from Topic ({}, {})",
            self.topic.name(),
            self.topic.type_desc()
        );
        let mut hc = self.rhc.write();
        let (keys, changes) = hc.get_ready_changes();
        let sample_infos = changes
            .iter()
            .map(|change| hc.change2sample_info(change))
            .collect();
        let samples = self.deserialize_changes(changes, &sample_infos);
        for si in sample_infos {
            if si.valid_data {
                hc.update_remote_instance_view_state(si.instance_handle, true);
            }
        }
        for key in keys {
            hc.mark_change_read(&key);
        }
        samples
    }

    pub fn take_instance(&self, instance_handle: InstanceHandle) -> Vec<DataSample<R>> {
        info!(
            "DataReader::take_instance({}) from Topic ({}, {})",
            instance_handle,
            self.topic.name(),
            self.topic.type_desc()
        );
        let mut hc = self.rhc.write();
        let (keys, changes) = hc.get_ready_instance_changes(instance_handle);
        let sample_infos = changes
            .iter()
            .map(|change| hc.change2sample_info(change))
            .collect();
        let samples = self.deserialize_changes(changes, &sample_infos);
        for si in sample_infos {
            if si.valid_data {
                hc.update_remote_instance_view_state(si.instance_handle, true);
            }
        }
        for key in keys.iter() {
            hc.remove_change(key, true);
        }
        samples
    }

    pub fn read_instance(&self, instance_handle: InstanceHandle) -> Vec<DataSample<R>> {
        info!(
            "DataReader::read_instance({}) from Topic ({}, {})",
            instance_handle,
            self.topic.name(),
            self.topic.type_desc()
        );
        let mut hc = self.rhc.write();
        let (keys, changes) = hc.get_ready_instance_changes(instance_handle);
        let sample_infos = changes
            .iter()
            .map(|change| hc.change2sample_info(change))
            .collect();
        let samples = self.deserialize_changes(changes, &sample_infos);
        for si in sample_infos {
            if si.valid_data {
                hc.update_remote_instance_view_state(si.instance_handle, true);
            }
        }
        for key in keys {
            hc.mark_change_read(&key);
        }
        samples
    }

    fn deserialize_changes(
        &self,
        changes: Vec<&CacheChange>,
        sample_infos: &Vec<SampleInfo>,
    ) -> Vec<DataSample<R>> {
        let mut v: Vec<DataSample<R>> = Vec::new();
        for (d, si) in changes
            .iter()
            .zip(sample_infos)
            .map(|(change, sample_info)| (change.data_value(), sample_info))
        {
            if let Some(sp) = d {
                let received_bytes = sp.to_bytes();
                let encapsulation_kind =
                    RepresentationIdentifier::new([received_bytes[0], received_bytes[1]]);
                let _encapsulation_option = [received_bytes[2], received_bytes[3]];
                let endianness = match encapsulation_kind {
                    RepresentationIdentifier::CDR_LE => Endianness::LittleEndian,
                    RepresentationIdentifier::CDR_BE => Endianness::BigEndian,
                    RepresentationIdentifier::PL_CDR_BE | RepresentationIdentifier::PL_CDR_LE => {
                        // payload is Key
                        v.push(DataSample::new(None, *si));
                        continue;
                    }
                    rep => {
                        error!("unknown RepresentationIdentifier: {:?}", rep.bytes());
                        v.push(DataSample::new(None, *si));
                        continue;
                    }
                };
                match R::read_from_buffer_with_ctx(endianness, &received_bytes[4..]) {
                    Ok(data) => v.push(DataSample::new(Some(data), *si)),
                    Err(e) => error!(
                        "DataReader failed to deserialize: '{}'\n\tDataReader: {}\n\tTopic: {}",
                        e, self._reader_guid, self.topic
                    ),
                }
            } else {
                v.push(DataSample::new(None, *si));
            }
        }
        v
    }
    pub fn get_qos(&self) -> DataReaderQosPolicies {
        self._qos.clone()
    }
    pub fn set_qos(&mut self, qos: DataReaderQosPolicies) {
        self._qos = qos;
    }

    /// get DataReaderStatusChanged
    ///
    /// This method is non_blocking, so if failed to get DataReaderStatusChanged, this method returns Err.
    /// DataReader implement mio::Evented, so you can gegister DataReader to mio v0.6's Poll.
    /// Poll DataReader, to ensure get DataReaderStatusChanged.
    pub fn try_recv(&self) -> Result<DataReaderStatusChanged, std::sync::mpsc::TryRecvError> {
        self.reader_state_receiver.try_recv()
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
    ///   if the handle is recognized and currently managed by this `DataReader`.
    ///   For types without keys, this returns the unit type `()`.
    /// * `None` - If the provided `InstanceHandle` is `HANDLE_NIL`, or does not
    ///   correspond to any active instance known to this `DataReader`.
    pub fn get_key_value(_handle: InstanceHandle) -> Option<R::KeyHolder> {
        todo!();
    }
}

impl<R: for<'a> Readable<'a, Endianness> + DdsData> Drop for DataReader<R> {
    fn drop(&mut self) {
        if self._reader_guid.entity_id.is_builtin() {
            return;
        }
        if let Err(e) = self.drop_entity_sender.send(self._reader_guid) {
            warn!(
                "failed send drop_entity_sender: {}\n\tDataReader: {}",
                e, self._reader_guid
            );
        }
    }
}

impl<R: for<'a> Readable<'a, Endianness> + DdsData> Evented for DataReader<R> {
    fn register(
        &self,
        poll: &Poll,
        token: Token,
        interests: Ready,
        opts: PollOpt,
    ) -> io::Result<()> {
        self.reader_state_receiver
            .register(poll, token, interests, opts)
    }
    fn reregister(
        &self,
        poll: &Poll,
        token: Token,
        interests: Ready,
        opts: PollOpt,
    ) -> io::Result<()> {
        self.reader_state_receiver
            .reregister(poll, token, interests, opts)
    }
    fn deregister(&self, poll: &Poll) -> io::Result<()> {
        self.reader_state_receiver.deregister(poll)
    }
}
