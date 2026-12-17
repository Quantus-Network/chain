//! Substrate Node Template CLI library.
#![warn(missing_docs)]

#[cfg(feature = "runtime-benchmarks")]
mod benchmarking;
mod chain_spec;
mod cli;
mod command;
mod miner_server;
mod prometheus;
mod public_batch_aggregator;
mod rpc;
mod service;
mod state_rpc;
#[cfg(test)]
mod tests;
mod txwatch;
mod zktree_rpc;

#[allow(clippy::result_large_err)]
fn main() -> sc_cli::Result<()> {
	command::run()
}
