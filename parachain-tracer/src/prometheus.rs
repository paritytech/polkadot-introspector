// Copyright 2022 Parity Technologies (UK) Ltd.
// This file is part of polkadot-introspector.
//
// polkadot-introspector is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// polkadot-introspector is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with polkadot-introspector.  If not, see <http://www.gnu.org/licenses/>.

use crate::{
	RELAY_CHAIN_ID_STR,
	aura_slots::{ClosedSlot, MissedSlotKind},
	types::{DisputesTracker, ParachainProgressUpdate},
};
use clap::Parser;
use color_eyre::Result;
use mockall::automock;
use polkadot_introspector_essentials::{
	chain_events::SubxtDisputeResult, constants::STANDARD_BLOCK_TIME, types::AccountId32,
};
use prometheus_endpoint::{
	Registry,
	prometheus::{Gauge, HistogramOpts, HistogramVec, IntCounterVec, IntGaugeVec, Opts},
};
use std::{net::ToSocketAddrs, time::Duration};

#[derive(Clone, Debug, Parser, Default)]
#[clap(rename_all = "kebab-case")]
pub struct ParachainTracerPrometheusOptions {
	/// Address to bind Prometheus listener
	#[clap(short = 'a', long = "address", default_value = "0.0.0.0")]
	address: String,
	/// Port to bind Prometheus listener
	#[clap(short = 'p', long = "port", default_value = "65432")]
	port: u16,
}

#[derive(Clone)]
struct DisputesMetrics {
	/// Number of candidates disputed.
	disputed_count: IntCounterVec,
	/// Number of disputes concluded as valid
	concluded_valid: IntCounterVec,
	/// Number of disputes concluded as invalid
	concluded_invalid: IntCounterVec,
	/// Number of disputes that timed out
	concluded_timed_out: IntCounterVec,
	/// Average resolution time in blocks
	resolution_time: HistogramVec,
	/// Validators that initiated a dispute
	initiators: IntCounterVec,
	/// Validators that misbehaved in a dispute
	misbehaving_validators: IntCounterVec,
}

#[derive(Clone)]
struct MetricsInner {
	/// Number of backed candidates.
	backed_count: IntCounterVec,
	/// Number of skipped slots, where no candidate was backed and availability core
	/// was free.
	skipped_slots: IntCounterVec,
	/// Number of candidates included.
	included_count: IntCounterVec,
	/// Disputes stats
	disputes_stats: DisputesMetrics,
	/// Block time measurements for relay parent blocks
	relay_block_times: HistogramVec,
	/// Relative time measurements (in standard blocks) for relay parent blocks
	relay_skipped_slots: IntCounterVec,
	/// Tracks authors that missed their slots in the relay chain
	relay_authors_missing_slots: IntCounterVec,
	/// Aura slots with a finding, per collator and kind
	collators_missing_slots: IntCounterVec,
	/// Closed Aura slots per collator
	collators_owned_slots: IntCounterVec,
	/// Expected minus built blocks over the Aura slots with a finding, per collator
	collators_missing_blocks: IntCounterVec,
	/// Relay chain candidate metrics (backed, included, timed out)
	relay_candidate_statuses: HistogramVec,
	/// Number of slow availability events.
	slow_avail_count: IntCounterVec,
	/// Number of low bitfield propagation events.
	low_bitfields_count: IntCounterVec,
	/// Number of bitfields being set
	bitfields: IntGaugeVec,
	/// Average candidate inclusion time measured in relay chain blocks.
	para_block_times: HistogramVec,
	/// Average candidate backing time measured in relay chain blocks (will be 1 for non async-backing case)
	para_backing_times: HistogramVec,
	/// Average candidate inclusion time measured in seconds.
	para_block_times_sec: HistogramVec,
	/// Finality lag
	finality_lag: Gauge,
	/// Session number
	session: Gauge,
}

#[automock]
/// Common methods for parachain metrics tracker
pub trait PrometheusMetrics {
	/// Set counters to zero for continuous charts
	fn init_counters(&self, para_id: u32);
	/// Update metrics on candidate backing
	fn on_backed(&self, para_id: u32);
	/// Update relay chain specific metrics on new relay block
	fn on_new_relay_block(
		&self,
		backed: usize,
		included: usize,
		timed_out: usize,
		block_time: Option<Duration>,
		block_number: u32,
		missing_authors: Vec<String>,
	);
	/// Update metrics on new block
	// fn on_block(&self, time: Duration, para_id: u32);
	/// Update metrics on slow availability
	fn on_slow_availability(&self, para_id: u32);
	/// Update metrics on bitfields propogation
	fn on_bitfields(&self, nbitfields: u32, is_low: bool, para_id: u32);
	/// Update metrics on skipped slot
	fn on_skipped_slot(&self, update: &ParachainProgressUpdate);
	/// Set the Aura slot counters of collators to zero, keeping the counts they have
	fn init_collator_counters(&self, collators: &[AccountId32], para_id: u32);
	/// Update metrics on a closed Aura slot of a parachain
	fn on_collator_slot(&self, slot: &ClosedSlot, para_id: u32);
	/// Update metrics on disputes
	fn on_disputed(&self, dispute_outcome: &DisputesTracker, para_id: u32);
	/// Update metrics on candidate inclusion
	fn on_included(
		&self,
		relay_parent_number: u32,
		previous_included: Option<u32>,
		backed_in: Option<u32>,
		para_block_time_sec: Option<Duration>,
		para_id: u32,
	);
	/// Update finality lag
	fn on_finality_lag(&self, lag: u32);
	/// Update session number
	fn on_new_session(&self, session: u32);
}

/// Parachain tracer prometheus metrics
#[derive(Default, Clone)]
pub struct Metrics(Option<MetricsInner>);

const HISTOGRAM_TIME_BUCKETS_BLOCKS: &[f64] =
	&[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 12.0, 15.0, 25.0, 35.0, 50.0];
const HISTOGRAM_TIME_BUCKETS_SECONDS: &[f64] = &[3.0, 6.0, 12.0, 18.0, 24.0, 30.0, 36.0, 48.0, 60.0, 90.0, 120.0];
const HISTOGRAM_CANDIDATES_BUCKETS: &[f64] = &[
	0.0, 10.0, 20.0, 30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 110.0, 120.0, 130.0, 140.0, 150.0, 160.0, 170.0,
	180.0, 190.0, 200.0,
];

impl PrometheusMetrics for Metrics {
	fn on_backed(&self, para_id: u32) {
		if let Some(metrics) = &self.0 {
			metrics.backed_count.with_label_values(&[&para_id.to_string()[..]]).inc();
		}
	}

	fn on_new_relay_block(
		&self,
		backed: usize,
		included: usize,
		timed_out: usize,
		block_time: Option<Duration>,
		block_number: u32,
		missing_authors: Vec<String>,
	) {
		if let Some(metrics) = &self.0 {
			metrics
				.relay_candidate_statuses
				.with_label_values(&["backed"])
				.observe(backed as f64);
			metrics
				.relay_candidate_statuses
				.with_label_values(&["included"])
				.observe(included as f64);
			metrics
				.relay_candidate_statuses
				.with_label_values(&["timed_out"])
				.observe(timed_out as f64);

			if let Some(time) = block_time {
				let time = time.as_secs_f64().round();
				metrics.relay_block_times.with_label_values(&[RELAY_CHAIN_ID_STR]).observe(time);
				let skipped_slots = ((time / STANDARD_BLOCK_TIME).round() as u64).saturating_sub(1);
				if skipped_slots > 0 {
					metrics
						.relay_skipped_slots
						.with_label_values(&[RELAY_CHAIN_ID_STR])
						.inc_by(skipped_slots);
				}
			}
			for missing_author in missing_authors {
				metrics
					.relay_authors_missing_slots
					.with_label_values(&[&block_number.to_string(), &missing_author])
					.inc();
			}
		}
	}

	fn on_slow_availability(&self, para_id: u32) {
		if let Some(metrics) = &self.0 {
			metrics.slow_avail_count.with_label_values(&[&para_id.to_string()[..]]).inc();
		}
	}

	fn on_bitfields(&self, nbitfields: u32, is_low: bool, para_id: u32) {
		if let Some(metrics) = &self.0 {
			metrics
				.bitfields
				.with_label_values(&[&para_id.to_string()[..]])
				.set(nbitfields as i64);

			if is_low {
				metrics.low_bitfields_count.with_label_values(&[&para_id.to_string()[..]]).inc();
			}
		}
	}

	fn on_skipped_slot(&self, update: &ParachainProgressUpdate) {
		if let Some(metrics) = &self.0 {
			metrics
				.skipped_slots
				.with_label_values(&[&update.para_id.to_string()[..]])
				.inc();
		}
	}

	fn init_collator_counters(&self, collators: &[AccountId32], para_id: u32) {
		if let Some(metrics) = &self.0 {
			let para_string = para_id.to_string();
			for collator in collators {
				let collator = collator.to_string();
				metrics.collators_owned_slots.with_label_values(&[&para_string, &collator]);
				metrics.collators_missing_blocks.with_label_values(&[&para_string, &collator]);
				for kind in MissedSlotKind::ALL {
					metrics
						.collators_missing_slots
						.with_label_values(&[&para_string, &collator, kind.metric_label()]);
				}
			}
		}
	}

	fn on_collator_slot(&self, slot: &ClosedSlot, para_id: u32) {
		if let Some(metrics) = &self.0 {
			let para_string = para_id.to_string();
			let collator = slot.owner.to_string();
			metrics
				.collators_owned_slots
				.with_label_values(&[&para_string, &collator])
				.inc();
			if let Some(kind) = slot.kind {
				metrics
					.collators_missing_slots
					.with_label_values(&[&para_string, &collator, kind.metric_label()])
					.inc();
				metrics
					.collators_missing_blocks
					.with_label_values(&[&para_string, &collator])
					.inc_by(slot.missing_blocks().into());
			}
		}
	}

	// Resets IntCounterVec metrics at the beginning to show proper charts in Prometheus
	fn init_counters(&self, para_id: u32) {
		if let Some(metrics) = &self.0 {
			let para_string = para_id.to_string();

			metrics.backed_count.with_label_values(&[&para_string]).reset();
			metrics.included_count.with_label_values(&[&para_string]).reset();
			metrics.low_bitfields_count.with_label_values(&[&para_string]).reset();
			metrics.slow_avail_count.with_label_values(&[&para_string]).reset();
			metrics.skipped_slots.with_label_values(&[&para_string]).reset();
			metrics.relay_skipped_slots.with_label_values(&[&para_string]).reset();
			metrics.disputes_stats.disputed_count.with_label_values(&[&para_string]).reset();
			metrics
				.disputes_stats
				.concluded_valid
				.with_label_values(&[&para_string])
				.reset();
			metrics
				.disputes_stats
				.concluded_invalid
				.with_label_values(&[&para_string])
				.reset();
			metrics
				.disputes_stats
				.concluded_timed_out
				.with_label_values(&[&para_string])
				.reset();
		}
	}

	fn on_disputed(&self, dispute_outcome: &DisputesTracker, para_id: u32) {
		if let Some(metrics) = &self.0 {
			let para_string = para_id.to_string();

			metrics.disputes_stats.disputed_count.with_label_values(&[&para_string]).inc();
			metrics
				.disputes_stats
				.resolution_time
				.with_label_values(&[&para_string])
				.observe(dispute_outcome.resolve_time as f64);

			match dispute_outcome.outcome {
				SubxtDisputeResult::Valid =>
					metrics.disputes_stats.concluded_valid.with_label_values(&[&para_string]).inc(),
				SubxtDisputeResult::Invalid => metrics
					.disputes_stats
					.concluded_invalid
					.with_label_values(&[&para_string])
					.inc(),
				SubxtDisputeResult::TimedOut => metrics
					.disputes_stats
					.concluded_timed_out
					.with_label_values(&[&para_string])
					.inc(),
			}

			for (index, address) in dispute_outcome.initiators.iter() {
				metrics
					.disputes_stats
					.initiators
					.with_label_values(&[
						&para_string,
						&index.to_string(),
						&dispute_outcome.session_index.to_string(),
						address,
					])
					.inc();
			}
			for (index, address) in dispute_outcome.misbehaving_validators.iter() {
				metrics
					.disputes_stats
					.misbehaving_validators
					.with_label_values(&[
						&para_string,
						&index.to_string(),
						&dispute_outcome.session_index.to_string(),
						address,
					])
					.inc();
			}
		}
	}

	fn on_included(
		&self,
		relay_parent_number: u32,
		previous_included: Option<u32>,
		backed_in: Option<u32>,
		para_block_time_sec: Option<Duration>,
		para_id: u32,
	) {
		if let Some(metrics) = &self.0 {
			let para_str: String = para_id.to_string();
			metrics.included_count.with_label_values(&[&para_str[..]]).inc();

			if let Some(previous_block_number) = previous_included {
				metrics
					.para_block_times
					.with_label_values(&[&para_str[..]])
					.observe(relay_parent_number.saturating_sub(previous_block_number) as f64);
			}
			if let Some(time) = para_block_time_sec {
				metrics
					.para_block_times_sec
					.with_label_values(&[&para_str[..]])
					.observe(time.as_secs_f64().round());
			}
			if let Some(backed_in) = backed_in {
				metrics
					.para_backing_times
					.with_label_values(&[&para_str[..]])
					.observe(backed_in as f64);
			}
		}
	}

	fn on_finality_lag(&self, lag: u32) {
		if let Some(metrics) = &self.0 {
			metrics.finality_lag.set(lag.into());
		}
	}

	fn on_new_session(&self, session: u32) {
		if let Some(metrics) = &self.0 {
			metrics.session.set(session.into());
		}
	}
}

pub async fn run_prometheus_endpoint(prometheus_opts: &ParachainTracerPrometheusOptions) -> Result<Metrics> {
	let prometheus_registry = Registry::new_custom(Some("introspector".into()), None)?;
	let metrics = register_metrics(&prometheus_registry)?;
	let socket_addr_str = format!("{}:{}", prometheus_opts.address, prometheus_opts.port);
	for addr in socket_addr_str.to_socket_addrs()? {
		let prometheus_registry = prometheus_registry.clone();
		tokio::spawn(prometheus_endpoint::init_prometheus(addr, prometheus_registry));
	}

	Ok(metrics)
}

fn register_metrics(registry: &Registry) -> Result<Metrics> {
	let disputes_stats = DisputesMetrics {
		disputed_count: prometheus_endpoint::register(
			IntCounterVec::new(Opts::new("pc_disputed_count", "Number of disputed candidates"), &["parachain_id"])?,
			registry,
		)?,
		concluded_valid: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new("pc_disputed_valid_count", "Number of disputed candidates concluded valid"),
				&["parachain_id"],
			)?,
			registry,
		)?,
		concluded_invalid: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new("pc_disputed_invalid_count", "Number of disputed candidates concluded invalid"),
				&["parachain_id"],
			)?,
			registry,
		)?,
		concluded_timed_out: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new("pc_disputed_timed_out_count", "Number of disputed candidates that timed out"),
				&["parachain_id"],
			)?,
			registry,
		)?,
		resolution_time: prometheus_endpoint::register(
			HistogramVec::new(
				HistogramOpts::new("pc_disputed_resolve_time", "Dispute resolution time in relay parent blocks")
					.buckets(HISTOGRAM_TIME_BUCKETS_BLOCKS.into()),
				&["parachain_id"],
			)?,
			registry,
		)?,
		initiators: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new("pc_disputed_initiators", "Validators that initiated a dispute"),
				&["parachain_id", "validator_index", "session_index", "validator_address"],
			)?,
			registry,
		)?,
		misbehaving_validators: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new("pc_disputed_misbehaving_validators", "Validators that misbehaved in a dispute"),
				&["parachain_id", "validator_index", "session_index", "validator_address"],
			)?,
			registry,
		)?,
	};
	Ok(Metrics(Some(MetricsInner {
		backed_count: prometheus_endpoint::register(
			IntCounterVec::new(Opts::new("pc_backed_count", "Number of backed candidates"), &["parachain_id"])?,
			registry,
		)?,
		skipped_slots: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new(
					"pc_skipped_slots",
					"Number of skipped slots, where no candidate was backed and availability core was free",
				),
				&["parachain_id"],
			)?,
			registry,
		)?,
		included_count: prometheus_endpoint::register(
			IntCounterVec::new(Opts::new("pc_included_count", "Number of candidates included"), &["parachain_id"])?,
			registry,
		)?,
		disputes_stats,
		relay_block_times: prometheus_endpoint::register(
			HistogramVec::new(
				HistogramOpts::new(
					"pc_relay_block_time",
					"Relay chain block time measured in seconds, label `parachain_id` is deprecated",
				)
				.buckets(HISTOGRAM_TIME_BUCKETS_SECONDS.into()),
				&["parachain_id"],
			)?,
			registry,
		)?,
		relay_skipped_slots: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new(
					"pc_relay_skipped_slots",
					"Relay chain block time measured in standard blocks, label `parachain_id` is deprecated",
				),
				&["parachain_id"],
			)?,
			registry,
		)?,
		relay_authors_missing_slots: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new("pc_relay_authors_missing_slots", "Authors that missed their slots in the relay chain"),
				&["block_number", "author_account"],
			)?,
			registry,
		)?,
		collators_missing_slots: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new(
					"pc_collators_missing_slots",
					"Aura slots of a collator with fewer blocks than expected: missed, short or dropped",
				),
				&["parachain_id", "collator", "kind"],
			)?,
			registry,
		)?,
		collators_owned_slots: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new("pc_collators_owned_slots", "Closed Aura slots of a collator, with or without a finding"),
				&["parachain_id", "collator"],
			)?,
			registry,
		)?,
		collators_missing_blocks: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new(
					"pc_collators_missing_blocks",
					"Expected minus built blocks over the Aura slots of a collator with a finding",
				),
				&["parachain_id", "collator"],
			)?,
			registry,
		)?,
		relay_candidate_statuses: prometheus_endpoint::register(
			HistogramVec::new(
				HistogramOpts::new(
					"pc_relay_candidates",
					"Candidate's statuses per relay chain block (backed, included, timed out)",
				)
				.buckets(HISTOGRAM_CANDIDATES_BUCKETS.into()),
				&["status"],
			)?,
			registry,
		)?,
		slow_avail_count: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new(
					"pc_slow_available_count",
					"Number of slow availability events. We consider it slow when the relay chain block bitfield entries amounts to less than 2/3 one bits for the availability core to which the parachain is assigned",
				),
				&["parachain_id"],
			)?,
			registry,
		)?,
		low_bitfields_count: prometheus_endpoint::register(
			IntCounterVec::new(
				Opts::new(
					"pc_low_bitfields_count",
					"Number of low bitfields count events. This happens when a block author received the signed bitfields from less than 2/3 of the para validators",
				),
				&["parachain_id"],
			)?,
			registry,
		)?,
		bitfields: prometheus_endpoint::register(
			IntGaugeVec::new(Opts::new("pc_bitfields_count", "Number of bitfields"), &["parachain_id"]).unwrap(),
			registry,
		)?,
		para_block_times: prometheus_endpoint::register(
			HistogramVec::new(
				HistogramOpts::new("pc_para_block_time", "Parachain block time measured in relay chain blocks.")
					.buckets(HISTOGRAM_TIME_BUCKETS_BLOCKS.into()),
				&["parachain_id"],
			)?,
			registry,
		)?,
		para_block_times_sec: prometheus_endpoint::register(
			HistogramVec::new(
				HistogramOpts::new("pc_para_block_time_sec", "Parachain block time measured in seconds.")
					.buckets(HISTOGRAM_TIME_BUCKETS_SECONDS.into()),
				&["parachain_id"],
			)?,
			registry,
		)?,
		para_backing_times: prometheus_endpoint::register(
			HistogramVec::new(
				HistogramOpts::new("pc_para_backing_time", "Parachain backing time measured in relay chain blocks.")
					.buckets(HISTOGRAM_TIME_BUCKETS_BLOCKS.into()),
				&["parachain_id"],
			)?,
			registry,
		)?,
		finality_lag: prometheus_endpoint::register(Gauge::new("pc_finality_lag", "Finality lag")?, registry)?,
		session: prometheus_endpoint::register(Gauge::new("pc_session", "Session number")?, registry)?,
	})))
}
