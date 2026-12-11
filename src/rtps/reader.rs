use crate::dds::{
    key::KeyHash,
    qos::{policy::ReliabilityQosKind, DataReaderQosPolicies, DataWriterQosPolicies},
    Topic,
};
use crate::discovery::{
    discovery_db::{DiscoveryDB, EndpointState},
    structure::data::DiscoveredReaderData,
};
use crate::message::message_builder::MessageBuilder;
use crate::message::submessage::{
    element::{
        Gap, Heartbeat, Locator, RepresentationIdentifier, SequenceNumber, SequenceNumberSet,
        Timestamp,
    },
    submessage_flag::HeartbeatFlag,
};
use crate::network::udp_sender::UdpSender;
use crate::rtps::cache::{
    CacheChangeIng, DataMsgKind, HCKey, HistoryCache, HistoryCacheType, InstanceHandle,
    PayloadKind, WriterInstanceStateKind,
};
use crate::structure::{
    Duration, EntityId, GuidPrefix, RTPSEntity, ReaderProxy, TopicKind, WriterProxy, GUID,
};
use crate::DdsData;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use awkernel_sync::rwlock::RwLock;
use core::any::Any;
use core::marker::PhantomData;
use core::net::Ipv4Addr;
use core::time::Duration as CoreDuration;
use enumflags2::BitFlags;
use log::{debug, error, info, trace, warn};
use mio_extras::channel as mio_channel;
use speedy::{Endianness, Readable, Writable};

pub enum ReaderTimer {
    Heartbeat(EntityId, GUID), // self.entity_id, Writer GUID
    Deadline(EntityId, InstanceHandle, GUID, CoreDuration), // self.entity_id, InstanceHandle, Writer GUID, deadline.period
    Lifespan(EntityId, HCKey, Timestamp, CoreDuration), // self.entity_id, HCKey of the change, source Timestamp, lifespan.period
}

enum ReaderState {
    Initial,
    Waiting(BTreeSet<SequenceNumber>),
    Expect(SequenceNumber),
}

pub trait RtpsReader: Any + Send {
    fn delete_writer_proxy(&mut self, guid: GUID);
    fn delete_writer_proxy_with_prefix(&mut self, guid_prefix: GuidPrefix);
    fn is_matched_writer_instance_alive(
        &self,
        writer_guid: GUID,
        instance_handle: InstanceHandle,
    ) -> bool;
    fn get_guid(&self) -> GUID;
    fn topic_kind(&self) -> TopicKind;
    fn heartbeat_response_delay(&self) -> CoreDuration;
    fn get_min_remote_writer_lease_duration(&self) -> CoreDuration;
    fn matched_writer_add(
        &mut self,
        remote_writer_guid: GUID,
        unicast_locator_list: Vec<Locator>,
        multicast_locator_list: Vec<Locator>,
        data_max_size_serialized: i32,
        qos: DataWriterQosPolicies,
    );
    #[allow(clippy::too_many_arguments)]
    fn matched_writer_add_with_default_locator(
        &mut self,
        remote_writer_guid: GUID,
        unicast_locator_list: Vec<Locator>,
        multicast_locator_list: Vec<Locator>,
        default_unicast_locator_list: Vec<Locator>,
        default_multicast_locator_list: Vec<Locator>,
        data_max_size_serialized: i32,
        qos: DataWriterQosPolicies,
    ) -> Option<ReaderTimer>;
    fn sedp_data(&self) -> DiscoveredReaderData;
    fn add_change(
        &mut self,
        source_guid_prefix: GuidPrefix,
        change: CacheChangeIng,
        data_msg_kind: DataMsgKind,
    ) -> Option<Vec<ReaderTimer>>;
    fn check_liveliness(&mut self, disc_db: &mut DiscoveryDB);
    fn handle_heartbeat(
        &mut self,
        writer_guid: GUID,
        hb_flag: BitFlags<HeartbeatFlag>,
        heartbeat: &Heartbeat,
    ) -> Option<ReaderTimer>;
    fn handle_hb_response_timeout(&mut self, writer_guid: GUID);
    fn handle_gap(&mut self, writer_guid: GUID, gap: &Gap);
    fn notify_reqested_deadline_missed(&self, writer_guid: GUID, instance_handle: InstanceHandle);
    fn remove_change_if_exist(&mut self, key: HCKey);
    fn is_contain_writer(&self, writer_guid: GUID) -> bool;
    fn get_matched_writer_qos(&self, writer_guid: GUID) -> &DataWriterQosPolicies;
    fn is_writer_match(&self, topic_name: &str, data_type: &str) -> bool;
}
impl<R> RtpsReader for Reader<R>
where
    R: for<'a> Readable<'a, Endianness> + DdsData + Send + 'static,
{
    fn delete_writer_proxy(&mut self, guid: GUID) {
        let to_delete: Vec<GUID> = self
            .matched_writers
            .keys()
            .filter(|k| **k == guid)
            .copied()
            .collect();

        for d in to_delete {
            self.matched_writer_remove(d);
        }
        let to_delete: Vec<GUID> = self
            .unmatched_writers
            .keys()
            .filter(|k| **k == guid)
            .copied()
            .collect();

        for d in to_delete {
            self.unmatched_writer_remove(d);
        }

        self.reader_cache.write().remove_writer(guid);
    }
    fn delete_writer_proxy_with_prefix(&mut self, guid_prefix: GuidPrefix) {
        let to_delete: Vec<GUID> = self
            .matched_writers
            .keys()
            .filter(|k| k.guid_prefix == guid_prefix)
            .copied()
            .collect();

        for d in to_delete {
            self.matched_writer_remove(d);
            self.reader_cache.write().remove_writer(d)
        }
        let to_delete: Vec<GUID> = self
            .unmatched_writers
            .keys()
            .filter(|k| k.guid_prefix == guid_prefix)
            .copied()
            .collect();

        for d in to_delete {
            self.unmatched_writer_remove(d);
            self.reader_cache.write().remove_writer(d)
        }
    }
    fn is_matched_writer_instance_alive(
        &self,
        writer_guid: GUID,
        instance_handle: InstanceHandle,
    ) -> bool {
        self.reader_cache
            .read()
            .is_alive_remote_writer_instance(writer_guid, instance_handle)
    }
    fn get_guid(&self) -> GUID {
        self.guid
    }
    fn heartbeat_response_delay(&self) -> CoreDuration {
        CoreDuration::new(
            self.heartbeat_response_delay.seconds as u64,
            self.heartbeat_response_delay.fraction,
        )
    }
    fn topic_kind(&self) -> TopicKind {
        self.topic_kind
    }
    fn sedp_data(&self) -> DiscoveredReaderData {
        let proxy = ReaderProxy::new(
            self.guid,
            self.expectsinline_qos,
            self.unicast_locator_list.clone(),
            self.multicast_locator_list.clone(),
            Vec::new(),
            Vec::new(),
            self.qos.clone(),
            Arc::new(RwLock::new(HistoryCache::new(HistoryCacheType::Dummy))),
            true,
        );
        let sub_data = self.topic.sub_builtin_topic_data();
        DiscoveredReaderData::new(proxy, sub_data)
    }
    fn matched_writer_add(
        &mut self,
        remote_writer_guid: GUID,
        unicast_locator_list: Vec<Locator>,
        multicast_locator_list: Vec<Locator>,
        data_max_size_serialized: i32,
        qos: DataWriterQosPolicies,
    ) {
        self.matched_writer_add_with_default_locator(
            remote_writer_guid,
            unicast_locator_list,
            multicast_locator_list,
            Vec::new(),
            Vec::new(),
            data_max_size_serialized,
            qos,
        );
    }
    #[allow(clippy::too_many_arguments)]
    fn matched_writer_add_with_default_locator(
        &mut self,
        remote_writer_guid: GUID,
        unicast_locator_list: Vec<Locator>,
        multicast_locator_list: Vec<Locator>,
        default_unicast_locator_list: Vec<Locator>,
        default_multicast_locator_list: Vec<Locator>,
        data_max_size_serialized: i32,
        qos: DataWriterQosPolicies,
    ) -> Option<ReaderTimer> {
        let rt: Option<ReaderTimer>;
        if let std::collections::btree_map::Entry::Vacant(e) =
            self.matched_writers.entry(remote_writer_guid)
        {
            // discover new writer
            if let Err(e) = self.qos.is_compatible(&qos) {
                warn!(
                "Reader requested incompatible qos from Writer\n\tWriter: {}\n\tReader: {}\n\terror: {}",
                self.guid, remote_writer_guid, e
                );
                self.reader_state_notifier
                    .send(DataReaderStatusChanged::RequestedIncompatibleQos(e))
                    .expect("failed to send data via channel 'reader_state_notifier'");
                rt = None;
                return rt;
            }

            debug!(
                "add new matched Writer to Reader\n\tReader: {}\n\tWriter: {}",
                self.guid, remote_writer_guid
            );

            e.insert(WriterProxy::new(
                remote_writer_guid,
                unicast_locator_list,
                multicast_locator_list,
                default_unicast_locator_list,
                default_multicast_locator_list,
                data_max_size_serialized,
                qos,
                self.reader_cache.clone(),
            ));

            self.writer_communication_state
                .insert(remote_writer_guid, ReaderState::Initial);

            let sub_match_state = SubscriptionMatchedStatus::new(
                (self.matched_writers.len() + self.unmatched_writers.len()) as i32,
                1,
                self.matched_writers.len() as i32,
                1,
                remote_writer_guid,
            );
            self.reader_state_notifier
                .send(DataReaderStatusChanged::SubscriptionMatched(
                    sub_match_state,
                ))
                .expect("failed to send data via channel 'reader_state_notifier'");
            self.reader_state_notifier
                .send(DataReaderStatusChanged::LivelinessChanged(
                    LivelinessChangedStatus::new(
                        self.matched_writers.len() as i32,
                        self.unmatched_writers.len() as i32,
                        1,
                        0,
                        remote_writer_guid,
                    ),
                ))
                .expect("failed to send data via channel 'reader_state_notifier'");

            let deadline_period = self.qos.deadline().period;
            if deadline_period != Duration::INFINITE {
                if !self.is_keyed() {
                    rt = Some(ReaderTimer::Deadline(
                        self.guid.entity_id,
                        InstanceHandle::HANDLE_NO_KEY,
                        remote_writer_guid,
                        deadline_period.into(),
                    ));
                } else {
                    rt = None;
                }
            } else {
                rt = None;
            }
        } else {
            // receive SEDP message from known writer
            let remote_writer = self.matched_writers.get_mut(&remote_writer_guid).unwrap();
            macro_rules! update_proxy_if_need {
                ($name:ident) => {
                    if remote_writer.$name != $name {
                        remote_writer.$name = $name;
                        info!(
                            "Reader update matched Writer info\n\tReader: {}\n\tWriter: {}",
                            self.guid, remote_writer_guid
                        );
                    }
                };
            }
            update_proxy_if_need!(qos);
            update_proxy_if_need!(unicast_locator_list);
            update_proxy_if_need!(multicast_locator_list);
            update_proxy_if_need!(default_unicast_locator_list);
            update_proxy_if_need!(default_multicast_locator_list);
            update_proxy_if_need!(data_max_size_serialized);
            rt = None;
        }
        rt
    }
    fn add_change(
        &mut self,
        source_guid_prefix: GuidPrefix,
        change_ing: CacheChangeIng,
        data_msg_kind: DataMsgKind,
    ) -> Option<Vec<ReaderTimer>> {
        let writer_guid = GUID::new(source_guid_prefix, change_ing.writer_guid.entity_id);
        if let Some(wp) = self.unmatched_writers.remove(&writer_guid) {
            debug!(
                "rematched with unmatched writer\n\tReader: {}, Writer: {}",
                self.guid, wp.remote_writer_guid
            );
            self.matched_writers.insert(writer_guid, wp);
            self.reader_state_notifier
                .send(DataReaderStatusChanged::LivelinessChanged(
                    LivelinessChangedStatus::new(
                        self.matched_writers.len() as i32,
                        self.unmatched_writers.len() as i32,
                        1,
                        -1,
                        writer_guid,
                    ),
                ))
                .expect("failed to send data via channel 'reader_state_notifier'");
        }
        debug!(
            "Reader::add_change from Writer, seq_num: {}\n\tReader: {}\n\tWriter: {}",
            change_ing.sequence_number.0, self.guid, writer_guid
        );
        let lifespan = match self.matched_writers.get(&writer_guid) {
            Some(wp) => wp.qos.lifespan(),
            None => {
                warn!("attempt to add change to Reader from unmatched writers\n\tReader: {}\n\tWriter: {}", self.guid, writer_guid);
                return None;
            }
        };
        let deadline_period = self.qos.deadline().period;
        let mut rt: Vec<ReaderTimer> = Vec::new();
        let key_hash = match change_ing.key_hash {
            Some(kh) => kh,
            None => match change_ing.payload_kind {
                PayloadKind::Data => match change_ing.data_value() {
                    Some(data) => {
                        let received_bytes = data.to_bytes();
                        let encapsulation_kind =
                            RepresentationIdentifier::new([received_bytes[0], received_bytes[1]]);
                        let _encapsulation_option = [received_bytes[2], received_bytes[3]];
                        let endianness = match encapsulation_kind {
                            RepresentationIdentifier::CDR_LE
                            | RepresentationIdentifier::PL_CDR_LE => Endianness::LittleEndian,
                            RepresentationIdentifier::CDR_BE
                            | RepresentationIdentifier::PL_CDR_BE => Endianness::BigEndian,
                            rep => {
                                let bytes = rep.bytes();
                                error!(
                                    "expected encapsulation_kind CDR_LE or CDR_BE but not: [0x{:02x}, 0x{:02x}]",
                                    bytes[0], bytes[1]
                                );
                                return None;
                            }
                        };
                        match R::read_from_buffer_with_ctx(endianness, &received_bytes[4..]) {
                            Ok(d) => d.gen_key().unwrap_or(KeyHash::ZERO),
                            Err(_e) => KeyHash::ZERO,
                        }
                    }
                    None => KeyHash::ZERO,
                },
                PayloadKind::Key => {
                    // Based on packet captures of Cyclone DDS and Fast DDS, no cases where PID_KEYHASH is included in Key were observed, so this case is not expected (it is assumed to be included in InlineQoS).
                    KeyHash::ZERO
                }
                PayloadKind::Empty => KeyHash::ZERO,
            },
        };
        let ih = {
            let mut w = self.reader_cache.write();
            w.key_hashw2instance_handle(key_hash, writer_guid)
                .unwrap_or(
                    w.reader_register_instance(
                        key_hash,
                        WriterInstanceStateKind::Alive,
                        writer_guid,
                        self.qos.ownership(),
                        self.matched_writers
                            .get(&writer_guid)
                            .unwrap()
                            .qos
                            .ownership_strength(),
                        self.qos.resource_limits(),
                        self.is_keyed(),
                    ),
                )
        };
        if lifespan.0 != Duration::INFINITE {
            rt.push(ReaderTimer::Lifespan(
                self.entity_id(),
                HCKey {
                    guid: writer_guid,
                    seq_num: change_ing.sequence_number,
                },
                change_ing.timestamp,
                lifespan.0.into(),
            ))
        }
        if deadline_period != Duration::INFINITE {
            rt.push(ReaderTimer::Deadline(
                self.guid.entity_id,
                ih,
                writer_guid,
                deadline_period.into(),
            ));
        }
        let change = change_ing.gen_cache_change(ih);
        if self.is_reliable() {
            // Reliable Reader Behavior
            if let Err(e) = self.reader_cache.write().add_change(
                change.clone(),
                self.is_reliable(),
                self.qos.resource_limits(),
                self.qos.history(),
                data_msg_kind,
            ) {
                debug!(
                    "failed to add change to Reader: {}\n\tReader: {}\n\tWriter: {}",
                    e, self.guid, change.writer_guid
                );
                return if rt.is_empty() { None } else { Some(rt) };
            }
            match self.writer_communication_state.get_mut(&writer_guid) {
                Some(ReaderState::Initial) => (),
                Some(ReaderState::Waiting(wait_list)) => {
                    wait_list.remove(&change.sequence_number);
                    if wait_list.is_empty() {
                        self.reader_cache.write().flush();
                        self.reader_state_notifier
                            .send(DataReaderStatusChanged::DataAvailable)
                            .expect("failed to send data via chennel 'reader_state_notifier'");
                    }
                }
                Some(ReaderState::Expect(seq_num)) if change.sequence_number == *seq_num => {
                    self.reader_cache.write().flush();
                    self.reader_state_notifier
                        .send(DataReaderStatusChanged::DataAvailable)
                        .expect("failed to send data via channel 'reader_state_notifier'");
                    *seq_num += SequenceNumber(1);
                }
                Some(ReaderState::Expect(_seq_num)) => { /* nothing to do */ }
                None => (),
            };
            if let Some(writer_proxy) = self.matched_writers.get_mut(&writer_guid) {
                writer_proxy.received_change_set(change.sequence_number);
            } else {
                warn!(
                    "reached unreachable state: Reliable Reader attempted to add change from unmatched Writer\n\tReader: {}\n\tWriter: {}",
                    self.guid, writer_guid
                );
            }
            if rt.is_empty() {
                None
            } else {
                Some(rt)
            }
        } else {
            // remove from the WriterProxy the cache_state corresponding to a cache_change
            // that has been taken by the DataReader
            self.reader_cache
                .write()
                .get_taken()
                .iter()
                .for_each(|key| {
                    if let Some(wp) = self.matched_writers.get_mut(&key.guid) {
                        wp.remove_cache_state(&key.seq_num);
                    } else {
                        warn!(
                            "Reader failed get WriterProxy\n\tReader: {}\n\tWriter: {}",
                            self.guid, key.guid,
                        );
                    }
                });
            // BestEffort Reader Behavior
            if self.matched_writers.contains_key(&writer_guid) {
                let flag;
                let expected_seq_num;
                {
                    let writer_proxy = self
                        .matched_writers
                        .get(&writer_guid)
                        .expect("failed to get writer_proxy");
                    expected_seq_num = writer_proxy.available_changes_max() + SequenceNumber(1);
                    flag = change.sequence_number >= expected_seq_num;
                }
                if flag {
                    if let Err(e) = self.reader_cache.write().add_change(
                        change.clone(),
                        self.is_reliable(),
                        self.qos.resource_limits(),
                        self.qos.history(),
                        data_msg_kind,
                    ) {
                        warn!(
                            "failed to add change to Reader: {}\n\tReader: {}\n\tWriter: {}",
                            e, self.guid, change.writer_guid
                        );
                        return if rt.is_empty() { None } else { Some(rt) };
                    }
                    self.reader_cache.write().flush();
                    self.reader_state_notifier
                        .send(DataReaderStatusChanged::DataAvailable)
                        .expect("failed to send data via channell 'reader_state_notifier'");
                    let writer_proxy_mut = self
                        .matched_writers
                        .get_mut(&writer_guid)
                        .expect("failed to get writer_proxy_mut");
                    writer_proxy_mut.received_change_set(change.sequence_number);
                    if change.sequence_number > expected_seq_num {
                        writer_proxy_mut.lost_changes_update(change.sequence_number);
                    }
                } else {
                    warn!("BestEffort Reader receive change whose sequence_number({}) < expected_seq_num({})\n\tReader: {}\n\tWriter: {}", change.sequence_number.0, expected_seq_num.0, self.guid, writer_guid);
                }
            } else {
                warn!(
                    "reached unreachable state: BestEffort Reader attempted to add change from unmatched Writer\n\tReader: {}\n\tWriter: {}",
                    self.guid, writer_guid
                );
            }
            if rt.is_empty() {
                None
            } else {
                Some(rt)
            }
        }
    }
    fn get_min_remote_writer_lease_duration(&self) -> CoreDuration {
        let mut min_ld = Duration::INFINITE;
        for wp in self.matched_writers.values() {
            let wld = wp.qos.liveliness().lease_duration;
            if wld < min_ld {
                min_ld = wld;
            }
        }
        if min_ld == Duration::INFINITE {
            CoreDuration::new(10, 0)
        } else {
            CoreDuration::new(min_ld.seconds as u64, min_ld.fraction)
        }
    }
    fn check_liveliness(&mut self, disc_db: &mut DiscoveryDB) {
        let mut to_unmatch = Vec::new();
        for (guid, wp) in &self.matched_writers {
            let wld = wp.qos.liveliness().lease_duration;
            if wld == Duration::INFINITE {
                continue;
            }
            match disc_db.read_remote_writer(*guid) {
                EndpointState::Live(last_added) => {
                    let elapse =
                        Timestamp::now().expect("failed to get Timestamp::now()").checked_duration_since(&last_added).unwrap();
                    if elapse > wld.into() {
                        trace!("checked liveliness of writer Lost, ld: {:?}, elapse: {:?}\n\tReader: {}\n\tWriter: {}", wld, elapse, self.guid, guid);
                        to_unmatch.push(*guid);
                    }
                    trace!("checked liveliness of writer, ld: {:?}, elapse: {:?}\n\tReader: {}\n\tWriter: {}", wld, elapse, self.guid, guid);
                }
                EndpointState::LivelinessLost => to_unmatch.push(*guid),
                EndpointState::Unknown => warn!("reader requested check liveliness of Writer which EndpointState is Unknown\n\tReader: {}\n\tWriter: {}", self.guid, guid),
            }
        }
        for g in to_unmatch {
            disc_db.update_remote_writer_state(g, EndpointState::LivelinessLost);
            self.matched_writer_unmatch(g);
        }
    }
    fn handle_heartbeat(
        &mut self,
        writer_guid: GUID,
        hb_flag: BitFlags<HeartbeatFlag>,
        heartbeat: &Heartbeat,
    ) -> Option<ReaderTimer> {
        let rt: Option<ReaderTimer>;
        if let Some(wp) = self.unmatched_writers.remove(&writer_guid) {
            debug!(
                "rematched with unmatched writer\n\tReader: {}, Writer: {}",
                self.guid, wp.remote_writer_guid
            );
            self.matched_writers.insert(writer_guid, wp);
            self.reader_state_notifier
                .send(DataReaderStatusChanged::LivelinessChanged(
                    LivelinessChangedStatus::new(
                        self.matched_writers.len() as i32,
                        self.unmatched_writers.len() as i32,
                        1,
                        -1,
                        writer_guid,
                    ),
                ))
                .expect("failed to send data via channel 'reader_state_notifier'");
        }
        if let Some(writer_proxy) = self.matched_writers.get_mut(&writer_guid) {
            trace!(
                "Reader handle heartbeat {{ first_sn: {}, last_sn: {} }} from Writer\n\tReader: {}\n\tWriter: {}",
                heartbeat.first_sn.0,
                heartbeat.last_sn.0,
                self.guid,
                writer_guid,
            );

            let taken = self
                .reader_cache
                .write()
                .get_taken_less_than(writer_guid, heartbeat.first_sn);
            taken
                .iter()
                .for_each(|v| writer_proxy.remove_cache_state(&v.seq_num));

            writer_proxy.missing_changes_update(heartbeat.first_sn, heartbeat.last_sn);
            writer_proxy.lost_changes_update(heartbeat.first_sn);
        } else {
            warn!(
                "reader attempted to handle Heartbeat from unmatched Writer\n\tReader: {}\n\tWriter: {}",
                self.guid, writer_guid
            );
            rt = None;
            return rt;
        }
        if !hb_flag.contains(HeartbeatFlag::Final) {
            // to must_send_ack
            // Transition: T5
            // set timer whose duration is self.heartbeat_response_delay
            if self.heartbeat_response_delay == Duration::ZERO {
                trace!(
                    "Reader received Heartbeat: heartbeat_response_delay == 0\n\tReader: {}",
                    self.guid
                );
                self.handle_hb_response_timeout(writer_guid);
                rt = None;
            } else {
                rt = Some(ReaderTimer::Heartbeat(self.entity_id(), writer_guid));
            }
        } else if !hb_flag.contains(HeartbeatFlag::Liveliness) {
            // to may_send_ack
            if let Some(writer_proxy) = self.matched_writers.get_mut(&writer_guid) {
                if writer_proxy.missing_changes().is_empty() {
                    // to waiting
                    // Transition: T3
                    // nothing to do
                    rt = None;
                } else {
                    // to must_send_ack
                    // Transition: T4

                    // Transition: T5
                    // set timer whose duration is self.heartbeat_response_delay
                    if self.heartbeat_response_delay == Duration::ZERO {
                        trace!(
                            "Reader received Heartbeat: heartbeat_response_delay == 0\n\tReader: {}",
                            self.guid
                        );
                        self.handle_hb_response_timeout(writer_guid);
                        rt = None;
                    } else {
                        rt = Some(ReaderTimer::Heartbeat(self.entity_id(), writer_guid));
                    }
                }
            } else {
                rt = None;
            }
        } else {
            // to waiting
            // nothing to do
            rt = None;
        }
        rt
    }
    fn handle_hb_response_timeout(&mut self, writer_guid: GUID) {
        let self_guid = self.guid();
        let self_guid_prefix = self.guid_prefix();
        let self_entity_id = self.entity_id();
        trace!(
            "Reader::handle_hb_response_timeout\n\tReader: {}\n\tWriter: {}",
            self.guid,
            writer_guid
        );
        if let Some(writer_proxy) = self.matched_writers.get(&writer_guid) {
            let mut missing_seq_num_set = Vec::new();
            for change in writer_proxy.missing_changes() {
                missing_seq_num_set.push(change);
            }
            // rtps 2.3 spec 8.4.12.2.4 say, "missing_seq_num_set.base := the_writer_proxy.available_changes_max() + 1;",
            // but this have problem.
            // for instance, when droped SeqNum(1) and received SeqNum(2), base is set to SeqNum(2)
            // and set is [SeqNum(1)]. Bitmap can't represent value which is smaller than base.
            // So, On RustDDS, when there is some missing SeqNum, base is set to the smallest
            // SeqNum on the set.
            let missing_seq_num_set_base = if missing_seq_num_set.is_empty() {
                let base = writer_proxy.available_changes_max() + SequenceNumber(1);
                if let Some(state) = self.writer_communication_state.get_mut(&writer_guid) {
                    *state = ReaderState::Expect(base);
                    if self.reader_cache.write().flush() {
                        self.reader_state_notifier
                            .send(DataReaderStatusChanged::DataAvailable)
                            .expect("failed to send data via channel 'reader_state_notifier'");
                    }
                }
                base
            } else {
                if let Some(state) = self.writer_communication_state.get_mut(&writer_guid) {
                    let mut waiting = BTreeSet::new();
                    missing_seq_num_set.iter().for_each(|seq| {
                        waiting.insert(*seq);
                    });
                    *state = ReaderState::Waiting(waiting);
                }
                *missing_seq_num_set.iter().min().unwrap()
            };
            let reader_sn_state =
                SequenceNumberSet::from_vec(missing_seq_num_set_base, missing_seq_num_set);
            let ll_u = if let Some(ll_u) = Self::get_unicast_ll_from_proxy(self_guid, writer_proxy)
            {
                ll_u
            } else {
                return;
            };

            let bitmap_base = reader_sn_state.bitmap_base;
            let num_bits = reader_sn_state.num_bits;
            let mut message_builder = MessageBuilder::new();
            message_builder.info_dst(self.endianness, writer_proxy.remote_writer_guid.guid_prefix);
            message_builder.acknack(
                self.endianness,
                writer_guid.entity_id,
                self_entity_id,
                reader_sn_state,
                1,
                false,
            );
            let message = message_builder.build(self_guid_prefix);
            let message_buf = message
                .write_to_vec_with_ctx(self.endianness)
                .expect("failed to serialize message");

            for loc in ll_u {
                self.send_msg_to_locator(
                    loc,
                    &message_buf,
                    &format!(
                        "acknack {{ base: {}, numBits: {} }}",
                        bitmap_base.0, num_bits
                    ),
                );
            }
        } else {
            warn!(
                "Reader attempted to send Heartbeat to Writer but, not found from self.matched_writers\n\tReader: {}\n\tWriter: {}",
                self.guid, writer_guid
            );
        }
    }
    fn handle_gap(&mut self, writer_guid: GUID, gap: &Gap) {
        trace!("reader handle gap from writer. start:{}, base: {}, list: {:?}\n\tReader: {}, writer: {}", gap.gap_start.0, gap.gap_list.base().0, gap.gap_list.set(), self.guid, writer_guid);
        if let Some(wp) = self.unmatched_writers.remove(&writer_guid) {
            debug!(
                "rematched with unmatched writer\n\tReader: {}, Writer: {}",
                self.guid, wp.remote_writer_guid
            );
            self.matched_writers.insert(writer_guid, wp);
            self.reader_state_notifier
                .send(DataReaderStatusChanged::LivelinessChanged(
                    LivelinessChangedStatus::new(
                        self.matched_writers.len() as i32,
                        self.unmatched_writers.len() as i32,
                        1,
                        -1,
                        writer_guid,
                    ),
                ))
                .expect("failed to send data via channel 'reader_state_notifier'");
        }

        macro_rules! remove_seqnum_from_wait_list {
            ($seq_num:ident) => {
                if let Some(ReaderState::Waiting(wait_list)) =
                    self.writer_communication_state.get_mut(&writer_guid)
                {
                    wait_list.remove(&$seq_num);
                }
            };
        }

        if let Some(writer_proxy) = self.matched_writers.get_mut(&writer_guid) {
            let mut seq_num = gap.gap_start;
            while seq_num < gap.gap_list.base() {
                writer_proxy.irrelevant_change_set(seq_num);
                remove_seqnum_from_wait_list!(seq_num);
                seq_num += SequenceNumber(1);
            }
            for seq_num in gap.gap_list.set() {
                writer_proxy.irrelevant_change_set(seq_num);
                remove_seqnum_from_wait_list!(seq_num);
            }
        } else {
            warn!(
                "Reader attempted to handle GAP from unmatched Writer\n\tReader: {}\n\tWriter: {}",
                self.guid, writer_guid
            );
        }
    }
    fn notify_reqested_deadline_missed(&self, writer_guid: GUID, instance_handle: InstanceHandle) {
        self.reader_state_notifier
            .send(DataReaderStatusChanged::RequestedDeadlineMissed(
                writer_guid,
                instance_handle,
            ))
            .expect("failed to send data via channel 'reader_state_notifier'");
        info!("Reader requested deadline missed\n\tReader: {}", self.guid);
    }
    fn remove_change_if_exist(&mut self, key: HCKey) {
        self.reader_cache.write().remove_change_if_exist(&key);
    }
    fn is_contain_writer(&self, writer_guid: GUID) -> bool {
        self.matched_writers.contains_key(&writer_guid)
            || self.unmatched_writers.contains_key(&writer_guid)
    }
    fn get_matched_writer_qos(&self, writer_guid: GUID) -> &DataWriterQosPolicies {
        if let Some(wp) = self.matched_writers.get(&writer_guid) {
            &wp.qos
        } else if let Some(wp) = self.unmatched_writers.get(&writer_guid) {
            &wp.qos
        } else {
            panic!(
                "not found Writer matched to Reader\n\tReader: {}\n\tWriter: {}",
                self.guid, writer_guid,
            )
        }
    }
    fn is_writer_match(&self, topic_name: &str, data_type: &str) -> bool {
        self.topic.name() == topic_name && self.topic.type_desc() == data_type
    }
}

/// RTPS StatefulReader
pub struct Reader<R: for<'a> Readable<'a, Endianness> + DdsData + Send> {
    data_phantom: PhantomData<R>,
    // Entity
    guid: GUID,
    // Endpoint
    topic_kind: TopicKind,
    reliability_level: ReliabilityQosKind,
    unicast_locator_list: Vec<Locator>,
    multicast_locator_list: Vec<Locator>,
    // Reader
    expectsinline_qos: bool,
    heartbeat_response_delay: Duration,
    reader_cache: Arc<RwLock<HistoryCache>>,
    // StatefulReader
    matched_writers: BTreeMap<GUID, WriterProxy>,
    unmatched_writers: BTreeMap<GUID, WriterProxy>,
    // This implementation spesific
    topic: Topic,
    qos: DataReaderQosPolicies,
    endianness: Endianness,
    reader_state_notifier: mio_channel::Sender<DataReaderStatusChanged>,
    udp_sender: Arc<UdpSender>,
    // for reodering
    writer_communication_state: BTreeMap<GUID, ReaderState>,
}

impl<R: for<'a> Readable<'a, Endianness> + DdsData + Send + 'static> Reader<R> {
    pub fn is_reliable(&self) -> bool {
        match self.reliability_level {
            ReliabilityQosKind::Reliable => true,
            ReliabilityQosKind::BestEffort => false,
        }
    }

    pub fn is_keyed(&self) -> bool {
        R::is_with_key()
    }

    fn matched_writer_unmatch(&mut self, guid: GUID) {
        if let Some(writer_proxy) = self.matched_writers.remove(&guid) {
            debug!(
                "writer unmatched\n\tReader: {}, Writer: {}",
                self.guid, writer_proxy.remote_writer_guid
            );
            self.unmatched_writers.insert(guid, writer_proxy);
            self.reader_state_notifier
                .send(DataReaderStatusChanged::LivelinessChanged(
                    LivelinessChangedStatus::new(
                        self.matched_writers.len() as i32,
                        self.unmatched_writers.len() as i32,
                        -1,
                        1,
                        guid,
                    ),
                ))
                .expect("failed to send data via channel 'reader_state_notifier'");
        }
    }

    #[inline]
    fn send_sub_unmatch(&self, guid: GUID) {
        self.reader_state_notifier
            .send(DataReaderStatusChanged::SubscriptionMatched(
                SubscriptionMatchedStatus::new(
                    (self.matched_writers.len() + self.unmatched_writers.len()) as i32,
                    0,
                    self.matched_writers.len() as i32,
                    -1,
                    guid,
                ),
            ))
            .expect("failed to send data via channel 'reader_state_notifier'");
    }

    #[inline]
    fn unmatched_writer_remove(&mut self, guid: GUID) {
        if self.unmatched_writers.remove(&guid).is_some() {
            debug!(
                "reader delete matched wirter\n\tReader: {}\n\tWriter: {}",
                self.guid, guid
            );
            self.writer_communication_state.remove(&guid);
            self.send_sub_unmatch(guid);
        } else {
            warn!(
                "reader attempted to delete unmatched wirter, but not found\n\tReader: {}\n\tWriter: {}",
                self.guid, guid
            );
        }
    }

    #[inline]
    fn matched_writer_remove(&mut self, guid: GUID) {
        if self.matched_writers.remove(&guid).is_some() {
            debug!(
                "reader delete matched wirter\n\tReader: {}\n\tWriter: {}",
                self.guid, guid
            );
            self.reader_cache.write().remove_change_from_writer(&guid);
            self.writer_communication_state.remove(&guid);
            self.reader_state_notifier
                .send(DataReaderStatusChanged::LivelinessChanged(
                    LivelinessChangedStatus::new(
                        self.matched_writers.len() as i32,
                        self.unmatched_writers.len() as i32,
                        -1,
                        1,
                        guid,
                    ),
                ))
                .expect("failed to send data via channel 'reader_state_notifier'");
            self.send_sub_unmatch(guid);
        } else {
            warn!(
                "reader attempted to delete matched wirter, but not found\n\tReader: {}\n\tWriter: {}",
                self.guid, guid
            );
        }
    }

    fn send_msg_to_locator(&self, loc: &Locator, msg_buf: &[u8], msg_kind: &str) {
        if loc.kind == Locator::KIND_UDPV4 {
            let port = loc.port;
            let addr = loc.address;
            trace!(
                "Reader send {} message to {}.{}.{}.{}:{}\n\tReader: {}",
                msg_kind,
                addr[12],
                addr[13],
                addr[14],
                addr[15],
                port,
                self.guid,
            );
            if Self::is_ipv4_multicast(&addr) {
                self.udp_sender.send_to_multicast(
                    msg_buf,
                    Ipv4Addr::new(addr[12], addr[13], addr[14], addr[15]),
                    port as u16,
                );
            } else {
                self.udp_sender.send_to_unicast(
                    msg_buf,
                    Ipv4Addr::new(addr[12], addr[13], addr[14], addr[15]),
                    port as u16,
                );
            }
        } else {
            error!("unsupported locator specified: {}", loc);
        }
    }

    fn get_unicast_ll_from_proxy(
        my_guid: GUID,
        writer_proxy: &WriterProxy,
    ) -> Option<&Vec<Locator>> {
        let ll_u = writer_proxy.get_unicast_locator_list();
        if ll_u.is_empty() {
            let ll_m = writer_proxy.get_multicast_locator_list();
            if ll_m.is_empty() {
                error!(
                    "Reader not found locator of Writer\n\tReader: {}\n\tWriter: {}",
                    my_guid, writer_proxy.remote_writer_guid
                );
                None
            } else {
                trace!("Reader attempted to get unicast locators from the WriterProxy, but not found. use multicast locators instead\n\tReader: {}\n\tWriter: {}", my_guid, writer_proxy.remote_writer_guid);
                Some(ll_m)
            }
        } else {
            Some(ll_u)
        }
    }

    fn is_ipv4_multicast(ipv4_addr: &[u8; 16]) -> bool {
        // 224.0.0.0 - 239.255.255.255
        ((ipv4_addr[12] >> 4) ^ 0b1110) == 0
    }
}

/// For more details on each variants, please refer to the DDS specification. DDS v1.4 spec, 2.2.4 Listeners, Conditions, and Wait-sets (<https://www.omg.org/spec/DDS/1.4/PDF#G5.1034386>)
///
/// The content for each variant has not been implemented yet, but it is planned to be implemented in the future.
pub enum DataReaderStatusChanged {
    SampleRejected,
    LivelinessChanged(LivelinessChangedStatus),
    RequestedDeadlineMissed(GUID, InstanceHandle),
    RequestedIncompatibleQos(String),
    DataAvailable,
    SampleLost,
    SubscriptionMatched(SubscriptionMatchedStatus),
}

pub struct SubscriptionMatchedStatus {
    pub total_count: i32,
    pub total_count_change: i32,
    pub current_count: i32,
    pub current_count_change: i32,
    /// This is diffarent form DDS spec.
    /// The GUID is remote writer's one.
    pub guid: GUID,
}

impl SubscriptionMatchedStatus {
    pub fn new(
        total_count: i32,
        total_count_change: i32,
        current_count: i32,
        current_count_change: i32,
        guid: GUID,
    ) -> Self {
        Self {
            total_count,
            total_count_change,
            current_count,
            current_count_change,
            guid,
        }
    }
}

pub struct LivelinessChangedStatus {
    pub alive_count: i32,
    pub not_alive_count: i32,
    pub alive_count_change: i32,
    pub not_alive_count_change: i32,
    /// This is diffarent form DDS spec.
    /// The GUID is remote writer's one.
    pub guid: GUID,
}

impl LivelinessChangedStatus {
    pub fn new(
        alive_count: i32,
        not_alive_count: i32,
        alive_count_change: i32,
        not_alive_count_change: i32,
        guid: GUID,
    ) -> Self {
        Self {
            alive_count,
            not_alive_count,
            alive_count_change,
            not_alive_count_change,
            guid,
        }
    }
}

pub(crate) trait ReaderIngredientsType: Any + Send {
    fn as_any(&self) -> &dyn Any;
    fn gen_new_reader(&self, udp_sender: Arc<UdpSender>) -> Box<dyn RtpsReader>;
}

impl<R: for<'a> Readable<'a, Endianness> + DdsData + Send + 'static> ReaderIngredientsType
    for ReaderIngredients<R>
{
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn gen_new_reader(&self, udp_sender: Arc<UdpSender>) -> Box<dyn RtpsReader> {
        let mut msg = String::new();
        msg += "\tunicast locators\n";
        for loc in &self.unicast_locator_list {
            msg += &format!("\t\t{loc}\n");
        }
        msg += "\tmulticast locators\n";
        for loc in &self.multicast_locator_list {
            msg += &format!("\t\t{loc}\n");
        }
        trace!(
            "created new Reader of Topic ({}, {}) with Locators\n{}\tReader: {}",
            self.topic.name(),
            self.topic.type_desc(),
            msg,
            self.guid,
        );
        let reader = Reader {
            data_phantom: PhantomData::<R>,
            guid: self.guid,
            topic_kind: self.topic.kind(),
            reliability_level: self.reliability_level,
            unicast_locator_list: self.unicast_locator_list.clone(),
            multicast_locator_list: self.multicast_locator_list.clone(),
            expectsinline_qos: self.expectsinline_qos,
            heartbeat_response_delay: self.heartbeat_response_delay,
            reader_cache: self.rhc.clone(),
            matched_writers: BTreeMap::new(),
            unmatched_writers: BTreeMap::new(),
            topic: self.topic.clone(),
            qos: self.qos.clone(),
            endianness: Endianness::LittleEndian,
            reader_state_notifier: self.reader_state_notifier.clone(),
            udp_sender,
            writer_communication_state: BTreeMap::new(),
        };
        Box::new(reader)
    }
}

#[derive(Clone)]
pub(crate) struct ReaderIngredients<R: for<'a> Readable<'a, Endianness> + DdsData + Send> {
    pub data_type: PhantomData<R>,
    // Entity
    pub guid: GUID,
    // Endpoint
    pub reliability_level: ReliabilityQosKind,
    pub unicast_locator_list: Vec<Locator>,
    pub multicast_locator_list: Vec<Locator>,
    // Reader
    pub expectsinline_qos: bool,
    pub heartbeat_response_delay: Duration,
    pub(crate) rhc: Arc<RwLock<HistoryCache>>,
    // This implementation spesific
    pub topic: Topic,
    pub qos: DataReaderQosPolicies,
    pub reader_state_notifier: mio_channel::Sender<DataReaderStatusChanged>,
}

impl<R: for<'a> Readable<'a, Endianness> + DdsData + Send> RTPSEntity for Reader<R> {
    fn guid(&self) -> GUID {
        self.guid
    }
}
