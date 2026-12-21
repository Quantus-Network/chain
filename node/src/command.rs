#[cfg(feature = "runtime-benchmarks")]
use crate::benchmarking::{inherent_benchmark_data, RemarkBuilder, TransferKeepAliveBuilder};
use crate::{
	chain_spec,
	cli::{Cli, QuantusAddressType, QuantusKeySubcommand, Subcommand},
	service,
};
#[cfg(feature = "runtime-benchmarks")]
use frame_benchmarking_cli::{BenchmarkCmd, ExtrinsicFactory, SUBSTRATE_REFERENCE_HARDWARE};
use qp_dilithium_crypto::{traits::WormholeAddress, Dilithium87Pair};
use qp_rusty_crystals_hdwallet::{
	derive_key_from_mnemonic, derive_wormhole_from_mnemonic, generate_mnemonic, mnemonic_to_seed,
	wormhole::WormholePair, SensitiveBytes32, SensitiveBytes64, QUANTUS_DILITHIUM_CHAIN_ID,
	QUANTUS_WORMHOLE_CHAIN_ID,
};
use quantus_runtime::Block;
#[cfg(feature = "runtime-benchmarks")]
use quantus_runtime::EXISTENTIAL_DEPOSIT;
use rand::Rng;
use sc_cli::SubstrateCli;
use sc_network::config::{NodeKeyConfig, Secret};
use sc_service::{BlocksPruning, PartialComponents, PruningMode};
use sp_core::{
	crypto::{AccountId32, Ss58AddressFormat, Ss58Codec},
	Pair, H256,
};
#[cfg(feature = "runtime-benchmarks")]
use sp_keyring::Sr25519Keyring;
use sp_runtime::traits::{AccountIdConversion, IdentifyAccount};
use zeroize::{Zeroize, Zeroizing};

#[derive(Debug, PartialEq)]
pub struct QuantusKeyDetails {
	pub address: String,
	pub raw_address: String,
	pub public_key_hex: String, // Full public key, hex encoded with "0x" prefix
	pub secret_key_hex: String, // Secret key, hex encoded with "0x" prefix
	pub seed_hex: String,       // Derived seed, hex encoded with "0x" prefix
	pub secret_phrase: Option<String>, // Newly generated mnemonic; None when caller supplied it
	pub inner_hash: Option<String>, // If wormhole key, this is first hash
}

impl Drop for QuantusKeyDetails {
	fn drop(&mut self) {
		self.secret_key_hex.zeroize();
		self.seed_hex.zeroize();
		if let Some(ref mut phrase) = self.secret_phrase {
			phrase.zeroize();
		}
	}
}

/// Trim a secret `String`, returning a `Zeroizing` copy and scrubbing the source
/// (including any leading/trailing whitespace that `trim()` would otherwise leave
/// in a discarded allocation).
fn take_trimmed_secret(mut value: String) -> Option<Zeroizing<String>> {
	let trimmed = value.trim();
	if trimmed.is_empty() {
		value.zeroize();
		return None;
	}
	let secret = Zeroizing::new(trimmed.to_string());
	value.zeroize();
	Some(secret)
}

/// Read a secret from stdin rather than argv, so it never appears in
/// `/proc/<pid>/cmdline`, shell history, or process-accounting/audit logs.
/// Prompts without echo on a terminal; otherwise reads one line (piped input).
/// The returned value is zeroized on drop; the untrimmed stdin buffer is scrubbed
/// before this returns.
#[allow(clippy::result_large_err)]
fn read_secret_from_stdin(prompt: &str) -> Result<Zeroizing<String>, sc_cli::Error> {
	use std::io::{BufRead, IsTerminal};
	let stdin = std::io::stdin();
	let value = if stdin.is_terminal() {
		rpassword::prompt_password(prompt)
			.map_err(|e| sc_cli::Error::Input(format!("failed to read secret: {e}")))?
	} else {
		let mut line = String::new();
		stdin
			.lock()
			.read_line(&mut line)
			.map_err(|e| sc_cli::Error::Input(format!("failed to read secret from stdin: {e}")))?;
		line
	};
	take_trimmed_secret(value)
		.ok_or_else(|| sc_cli::Error::Input("no secret provided on stdin".into()))
}

#[allow(clippy::result_large_err)]
pub fn generate_quantus_key(
	scheme: QuantusAddressType,
	seed: Option<String>,
	words: Option<String>,
	wallet_index: u32,
	no_derivation: bool,
) -> Result<QuantusKeyDetails, sc_cli::Error> {
	// Scrub caller-supplied secrets on every exit path (including early returns).
	let seed = seed.map(Zeroizing::new);
	let mut words = words.map(Zeroizing::new);

	match scheme {
		QuantusAddressType::Standard => {
			let mut words_to_print: Option<String> = None;
			let seed_for_pair: Zeroizing<Vec<u8>>;

			// Build the derivation path (all components must be hardened for lattice-based crypto)
			let path =
				format!("m/44'/{QUANTUS_DILITHIUM_CHAIN_ID}/{index}'/0'/0'", index = wallet_index);

			if let Some(ref words_phrase) = words {
				// Use provided mnemonic. The caller already knows it, so it is
				// deliberately NOT placed in `secret_phrase` for echoing back.
				if no_derivation {
					// Get raw seed from mnemonic (writes into `seed64`, which zeroizes on drop).
					let mut seed64 = SensitiveBytes64::zeroed();
					mnemonic_to_seed(words_phrase.to_string(), None, &mut seed64).map_err(|e| {
						eprintln!("Error processing provided words: {:?}", e);
						sc_cli::Error::Input("Failed to process provided words".into())
					})?;
					seed_for_pair = Zeroizing::new(seed64.as_bytes().to_vec());
				} else {
					println!("Deriving HD path: {}", path);
					let mut keypair = qp_rusty_crystals_hdwallet::ml_dsa_87::Keypair::zeroed();
					derive_key_from_mnemonic(words_phrase, None, &path, &mut keypair).map_err(
						|e| {
							eprintln!("Error deriving from mnemonic: {:?}", e);
							sc_cli::Error::Input("Failed to derive from mnemonic".into())
						},
					)?;
					let dilithium_pair = Dilithium87Pair::from_keypair(keypair);
					let account_id = AccountId32::from(dilithium_pair.public());
					return Ok(QuantusKeyDetails {
						address: account_id
							.to_ss58check_with_version(Ss58AddressFormat::custom(189)),
						raw_address: format!("0x{}", hex::encode(account_id)),
						public_key_hex: format!("0x{}", hex::encode(dilithium_pair.public())),
						secret_key_hex: format!("0x{}", hex::encode(dilithium_pair.secret_bytes())),
						seed_hex: "N/A (derived from mnemonic)".to_string(),
						secret_phrase: words_to_print,
						inner_hash: None,
					});
				}
			} else if let Some(ref hex_seed_str) = seed {
				// Slice off an optional 0x prefix without reallocating a second secret String.
				let hex = hex_seed_str.strip_prefix("0x").unwrap_or(hex_seed_str.as_str());

				if hex.len() != 128 {
					eprintln!(
						"Error: --seed must be a 128-character hex string (for a 64-byte seed)."
					);
					return Err("Invalid hex seed length".into());
				}
				let mut decoded_seed_bytes = hex::decode(hex).map_err(|_| {
					eprintln!("Error: --seed must be a valid hex string (0-9, a-f).");
					sc_cli::Error::Input("Invalid hex seed format".into())
				})?;
				if decoded_seed_bytes.len() != 64 {
					decoded_seed_bytes.zeroize();
					eprintln!("Error: Decoded hex seed must be exactly 64 bytes.");
					return Err("Invalid decoded hex seed length".into());
				}
				seed_for_pair = Zeroizing::new(std::mem::take(&mut decoded_seed_bytes));
			} else {
				// Generate new mnemonic from random entropy
				let mut entropy = [0u8; 32];
				rand::thread_rng().fill(&mut entropy);
				let mut sensitive_entropy = SensitiveBytes32::from(&mut entropy);
				let new_words = generate_mnemonic(&mut sensitive_entropy).map_err(|e| {
					eprintln!("Error generating new words: {:?}", e);
					sc_cli::Error::Input("Failed to generate new words".into())
				})?;
				words_to_print = Some(new_words.to_string());

				if no_derivation {
					// Get raw seed from mnemonic (writes into `seed64`, which zeroizes on drop).
					let mut seed64 = SensitiveBytes64::zeroed();
					mnemonic_to_seed(new_words.to_string(), None, &mut seed64).map_err(|e| {
						eprintln!("Error converting mnemonic to seed: {:?}", e);
						sc_cli::Error::Input("Failed to convert mnemonic to seed".into())
					})?;
					seed_for_pair = Zeroizing::new(seed64.as_bytes().to_vec());
				} else {
					println!("Deriving HD path: {}", path);
					let mut keypair = qp_rusty_crystals_hdwallet::ml_dsa_87::Keypair::zeroed();
					derive_key_from_mnemonic(&new_words, None, &path, &mut keypair).map_err(
						|e| {
							eprintln!("Error deriving from mnemonic: {:?}", e);
							sc_cli::Error::Input("Failed to derive from mnemonic".into())
						},
					)?;
					drop(new_words);
					let dilithium_pair = Dilithium87Pair::from_keypair(keypair);
					let account_id = AccountId32::from(dilithium_pair.public());
					return Ok(QuantusKeyDetails {
						address: account_id
							.to_ss58check_with_version(Ss58AddressFormat::custom(189)),
						raw_address: format!("0x{}", hex::encode(account_id)),
						public_key_hex: format!("0x{}", hex::encode(dilithium_pair.public())),
						secret_key_hex: format!("0x{}", hex::encode(dilithium_pair.secret_bytes())),
						seed_hex: "N/A (derived from mnemonic)".to_string(),
						secret_phrase: words_to_print,
						inner_hash: None,
					});
				}
			};

			let dilithium_pair = Dilithium87Pair::from_seed(&seed_for_pair).map_err(|e| {
				eprintln!("Error creating Dilithium87Pair: {:?}", e);
				sc_cli::Error::Input("Failed to create keypair".into())
			})?;

			let account_id = AccountId32::from(dilithium_pair.public());
			let seed_hex = format!("0x{}", hex::encode(&seed_for_pair));
			// `seed_for_pair` zeroizes here when dropped.
			drop(seed_for_pair);

			Ok(QuantusKeyDetails {
				address: account_id.to_ss58check_with_version(Ss58AddressFormat::custom(189)),
				raw_address: format!("0x{}", hex::encode(account_id)),
				public_key_hex: format!("0x{}", hex::encode(dilithium_pair.public())),
				secret_key_hex: format!("0x{}", hex::encode(dilithium_pair.secret_bytes())),
				seed_hex,
				secret_phrase: words_to_print,
				inner_hash: None,
			})
		},
		QuantusAddressType::Wormhole => {
			let path =
				format!("m/44'/{QUANTUS_WORMHOLE_CHAIN_ID}/{index}'/0'/0'", index = wallet_index);
			let words_to_print;
			let words_phrase: Zeroizing<String> = if let Some(w) = words.take() {
				// Caller-supplied mnemonic: not echoed back.
				words_to_print = None;
				w
			} else {
				let mut entropy = [0u8; 32];
				rand::thread_rng().fill(&mut entropy);
				let mut sensitive_entropy = SensitiveBytes32::from(&mut entropy);
				let new_words = generate_mnemonic(&mut sensitive_entropy).map_err(|e| {
					eprintln!("Error generating new words: {:?}", e);
					sc_cli::Error::Input("Failed to generate new words".into())
				})?;
				words_to_print = Some(new_words.to_string());
				new_words
			};

			let wormhole_pair = if no_derivation {
				let mut seed64 = SensitiveBytes64::zeroed();
				mnemonic_to_seed(words_phrase.to_string(), None, &mut seed64).map_err(|e| {
					eprintln!("Error processing provided words: {:?}", e);
					sc_cli::Error::Input("Failed to process provided words".into())
				})?;
				let mut seed32 = [0u8; 32];
				seed32.copy_from_slice(&seed64.as_bytes()[..32]);
				let mut sensitive_seed = SensitiveBytes32::from(&mut seed32);
				WormholePair::generate_new(&mut sensitive_seed)
			} else {
				println!("Deriving wormhole HD path: {}", path);
				let mut pair = WormholePair::zeroed();
				derive_wormhole_from_mnemonic(&words_phrase, None, &path, &mut pair).map_err(
					|e| {
						eprintln!("Error deriving wormhole from mnemonic: {:?}", e);
						sc_cli::Error::Input("Failed to derive wormhole from mnemonic".into())
					},
				)?;
				pair
			};
			// `words_phrase` zeroizes on drop here.

			let wormhole_address = WormholeAddress(H256::from(*wormhole_pair.address()));
			let account_id = wormhole_address.into_account();

			Ok(QuantusKeyDetails {
				address: account_id.to_ss58check(),
				raw_address: format!("0x{}", hex::encode(account_id)),
				public_key_hex: format!("0x{}", hex::encode(wormhole_pair.address())),
				secret_key_hex: format!("0x{}", hex::encode(wormhole_pair.secret().as_bytes())),
				seed_hex: "N/A (Wormhole)".to_string(),
				secret_phrase: words_to_print,
				inner_hash: Some(hex::encode(wormhole_pair.first_hash())),
			})
		},
	}
}

impl SubstrateCli for Cli {
	fn impl_name() -> String {
		"Quantus Node".into()
	}

	fn impl_version() -> String {
		env!("SUBSTRATE_CLI_IMPL_VERSION").into()
	}

	fn description() -> String {
		env!("CARGO_PKG_DESCRIPTION").into()
	}

	fn author() -> String {
		env!("CARGO_PKG_AUTHORS").into()
	}

	fn support_url() -> String {
		"support.anonymous.an".into()
	}

	fn copyright_start_year() -> i32 {
		2017
	}

	fn load_spec(&self, id: &str) -> Result<Box<dyn sc_service::ChainSpec>, String> {
		Ok(match id {
			"dev" =>
				Box::new(chain_spec::development_chain_spec()?) as Box<dyn sc_service::ChainSpec>,
			"heisenberg_live_spec" =>
				Box::new(chain_spec::heisenberg_chain_spec()?) as Box<dyn sc_service::ChainSpec>,
			"" | "heisenberg" => Box::new(chain_spec::ChainSpec::from_json_bytes(include_bytes!(
				"chain-specs/heisenberg.json"
			))?) as Box<dyn sc_service::ChainSpec>,
			"planck_live_spec" =>
				Box::new(chain_spec::planck_chain_spec()?) as Box<dyn sc_service::ChainSpec>,
			"planck" => Box::new(chain_spec::ChainSpec::from_json_bytes(include_bytes!(
				"chain-specs/planck.json"
			))?) as Box<dyn sc_service::ChainSpec>,
			"mainnet_live_spec" =>
				Box::new(chain_spec::mainnet_chain_spec()?) as Box<dyn sc_service::ChainSpec>,
			"mainnet" => Box::new(chain_spec::ChainSpec::from_json_bytes(include_bytes!(
				"chain-specs/mainnet.json"
			))?) as Box<dyn sc_service::ChainSpec>,
			path =>
				Box::new(chain_spec::ChainSpec::from_json_file(std::path::PathBuf::from(path))?)
					as Box<dyn sc_service::ChainSpec>,
		})
	}
}

/// Parse and run command line arguments
#[allow(clippy::result_large_err)]
pub fn run() -> sc_cli::Result<()> {
	sp_core::crypto::set_default_ss58_version(sp_core::crypto::Ss58AddressFormat::custom(189));

	let cli = Cli::from_args();
	match &cli.subcommand {
		Some(Subcommand::Key(cmd)) => {
			match cmd {
				QuantusKeySubcommand::Sc(sc_cmd) => sc_cmd.run(&cli),
				QuantusKeySubcommand::Quantus {
					scheme,
					seed,
					words,
					wallet_index,
					no_derivation,
					verbose,
				} => {
					// Secrets are read from stdin, never from argv (see cli.rs).
					// Move out of Zeroizing into generate_quantus_key, which immediately
					// re-wraps and zeroizes on every exit path.
					let seed_value = if *seed {
						Some(std::mem::take(&mut *read_secret_from_stdin(
							"Hex master seed (128 hex chars): ",
						)?))
					} else {
						None
					};
					let words_value = if *words {
						Some(std::mem::take(&mut *read_secret_from_stdin("BIP39 mnemonic: ")?))
					} else {
						None
					};
					match generate_quantus_key(
						scheme.clone(),
						seed_value,
						words_value,
						*wallet_index,
						*no_derivation,
					) {
						Ok(details) => {
							match scheme {
								QuantusAddressType::Standard => {
									println!("Generating Quantus Standard address...");
									if *seed {
										println!("Using provided hex seed...");
									} else if *words {
										println!("Using provided words phrase...");
									} else {
										println!(
                                            "No seed or words provided. Generating a new 24-word phrase..."
                                        );
									}

									if *no_derivation {
										println!("Derivation disabled (--no-derivation). Using master seed.");
									} else {
										println!(
											"Deriving child with index {} (path m/44'/{}/{}'/0'/0')",
											wallet_index, QUANTUS_DILITHIUM_CHAIN_ID, wallet_index
										);
									}

									println!(
										"XXXXXXXXXXXXXXX Quantus Account Details XXXXXXXXXXXXXXXXX"
									);
									if let Some(phrase) = &details.secret_phrase {
										println!("Secret phrase: {}", phrase);
									}
									// Include account index and derivation path in the output
									println!("Account index: {}", wallet_index);
									if *no_derivation {
										println!("Derivation path: master (no derivation)");
									} else {
										println!(
											"Derivation path: m/44'/{}/{}'/0'/0'",
											QUANTUS_DILITHIUM_CHAIN_ID, wallet_index
										);
									}
									println!("Address: {}", details.address);
									if *verbose {
										println!("Pub key: {}", details.public_key_hex);
									}
									println!(
                                        "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX"
                                    );
								},
								QuantusAddressType::Wormhole => {
									println!("Generating wormhole address...");
									println!(
                                        "XXXXXXXXXXXXXXX Quantus Wormhole Details XXXXXXXXXXXXXXXXX"
                                    );
									if let Some(phrase) = &details.secret_phrase {
										println!("Secret phrase: {}", phrase);
									}
									println!("Account index: {}", wallet_index);
									if *no_derivation {
										println!("Derivation path: master (no derivation)");
									} else {
										println!(
											"Derivation path: m/44'/{}/{}'/0'/0'",
											QUANTUS_WORMHOLE_CHAIN_ID, wallet_index
										);
									}
									println!("Address: {}", details.address);
									println!(
										"Inner Hash: 0x{}",
										details.inner_hash.as_deref().unwrap_or_default()
									);
									if *verbose {
										println!("Address hex: {}", details.public_key_hex);
									}
									println!(
                                        "XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX"
                                    );
								},
							}
							Ok(())
						},
						Err(e) => Err(e),
					}
				},
			}
		},
		Some(Subcommand::BuildSpec(cmd)) => {
			let runner = cli.create_runner(cmd)?;
			runner.sync_run(|config| cmd.run(config.chain_spec, config.network))
		},
		Some(Subcommand::CheckBlock(cmd)) => {
			let runner = cli.create_runner(cmd)?;
			runner.async_run(|config| {
				let PartialComponents { client, task_manager, import_queue, .. } =
					service::new_partial(&config)?;
				Ok((cmd.run(client, import_queue), task_manager))
			})
		},
		Some(Subcommand::ExportBlocks(cmd)) => {
			let runner = cli.create_runner(cmd)?;
			runner.async_run(|config| {
				let PartialComponents { client, task_manager, .. } = service::new_partial(&config)?;
				Ok((cmd.run(client, config.database), task_manager))
			})
		},
		Some(Subcommand::ExportState(cmd)) => {
			let runner = cli.create_runner(cmd)?;
			runner.async_run(|config| {
				let PartialComponents { client, task_manager, .. } = service::new_partial(&config)?;
				Ok((cmd.run(client, config.chain_spec), task_manager))
			})
		},
		Some(Subcommand::ImportBlocks(cmd)) => {
			let runner = cli.create_runner(cmd)?;
			runner.async_run(|config| {
				let PartialComponents { client, task_manager, import_queue, .. } =
					service::new_partial(&config)?;
				Ok((cmd.run(client, import_queue), task_manager))
			})
		},
		Some(Subcommand::PurgeChain(cmd)) => {
			let runner = cli.create_runner(cmd)?;
			runner.sync_run(|config| cmd.run(config.database))
		},
		Some(Subcommand::Revert(cmd)) => {
			let runner = cli.create_runner(cmd)?;
			runner.async_run(|config| {
				let PartialComponents { task_manager, backend, .. } =
					service::new_partial(&config)?;
				// Not `cmd.run`: its aux hook runs before the backend revert, but
				// the QPoW achieved-work cleanup has to observe what the backend
				// actually removed, so `sc_consensus_qpow::revert` owns both steps.
				let blocks = cmd.num.parse()?;
				Ok((
					async move {
						sc_consensus_qpow::revert::<quantus_runtime::opaque::Block, _>(
							&*backend, blocks,
						)
						.map_err(sc_cli::Error::from)
					},
					task_manager,
				))
			})
		},
		#[cfg(feature = "runtime-benchmarks")]
		Some(Subcommand::Benchmark(cmd)) => {
			let runner = cli.create_runner(cmd)?;

			runner.sync_run(|config| {
				// This switch needs to be in the client, since the client decides
				// which sub-commands it wants to support.
				match cmd {
					BenchmarkCmd::Pallet(cmd) => cmd
						.run_with_spec::<sp_runtime::traits::HashingFor<Block>, ()>(Some(
							config.chain_spec,
						)),
					BenchmarkCmd::Block(cmd) => {
						let PartialComponents { client, .. } = service::new_partial(&config)?;
						cmd.run(client)
					},
					BenchmarkCmd::Storage(cmd) => {
						let PartialComponents { client, backend, .. } =
							service::new_partial(&config)?;
						let db = backend.expose_db();
						let storage = backend.expose_storage();

						cmd.run(config, client, db, storage, None)
					},
					BenchmarkCmd::Overhead(cmd) => {
						let PartialComponents { client, .. } = service::new_partial(&config)?;
						let ext_builder = RemarkBuilder::new(client.clone());

						cmd.run(
							config.chain_spec.name().into(),
							client,
							inherent_benchmark_data()?,
							Vec::new(),
							&ext_builder,
							false,
						)
					},
					BenchmarkCmd::Extrinsic(cmd) => {
						let PartialComponents { client, .. } = service::new_partial(&config)?;
						// Register the *Remark* and *TKA* builders.
						let ext_factory = ExtrinsicFactory(vec![
							Box::new(RemarkBuilder::new(client.clone())),
							Box::new(TransferKeepAliveBuilder::new(
								client.clone(),
								Sr25519Keyring::Alice.to_account_id(),
								EXISTENTIAL_DEPOSIT,
							)),
						]);

						cmd.run(client, inherent_benchmark_data()?, Vec::new(), &ext_factory)
					},
					BenchmarkCmd::Machine(cmd) =>
						cmd.run(&config, SUBSTRATE_REFERENCE_HARDWARE.clone()),
				}
			})
		},
		Some(Subcommand::ChainInfo(cmd)) => {
			let runner = cli.create_runner(cmd)?;
			runner.sync_run(|config| cmd.run::<Block>(&config))
		},
		None => {
			log::info!("Run until exit ....");
			let runner = cli.create_runner(&cli.run)?;
			runner.run_node_until_exit(|mut config| async move {
				// Obligatory configuration for all node holders: QPoW never hard-finalizes blocks,
				// so state and blocks must remain uncanonicalized to permit arbitrarily deep
				// partition reconvergence.
				config.blocks_pruning = BlocksPruning::KeepAll;
				config.state_pruning = Some(PruningMode::ArchiveAll);

				// Note: We parse node_key_file here to make a Dilithium keypair.
				// We then override the net config object parsed by sc_cli so we don't have to
				// fork sc_cli.
				let key_path =
					if let Some(path_str) = &cli.run.network_params.node_key_params.node_key_file {
						let path = std::path::Path::new(path_str);
						if path.is_absolute() {
							path.to_path_buf()
						} else {
							// This is a valid assumption because the node is run from the shell;
							// still, current_dir can legitimately fail (e.g. a deleted cwd), so
							// surface an error instead of panicking.
							std::env::current_dir()
								.map_err(|e| {
									sc_cli::Error::Input(format!(
										"Could not resolve relative --node-key-file: failed to read the \
										 current directory: {}",
										e
									))
								})?
								.join(path)
						}
					} else {
						config.network.net_config_path.clone().unwrap().join("secret_dilithium")
					};

				log::debug!(target: "network", "node identity file: {:?}", key_path);

				config.network.node_key = NodeKeyConfig::Dilithium(Secret::File(key_path));

				// Network backend is set via --network-backend flag (handled by sc_cli)
				// Both libp2p and litep2p backends use Dilithium for node identity

				let rewards_account = match cli.rewards_inner_hash {
					Some(ref inner_hash) => {
						let hex_str = match inner_hash.strip_prefix("0x") {
							Some(s) => s,
							None => {
								eprintln!("Error: --rewards-inner-hash must start with '0x'.\n");
								eprintln!("To generate an inner hash, run:");
								eprintln!("  quantus-node key quantus --scheme wormhole\n");
								eprintln!(
									"Then pass the 'Inner Hash' value as --rewards-inner-hash."
								);
								return Err(sc_cli::Error::Input("Missing 0x prefix".into()));
							},
						};
						if hex_str.len() != 64 {
							eprintln!(
						"Error: --rewards-inner-hash must be a 0x-prefixed 32-byte hex string."
					);
							eprintln!("  Provided: {}", inner_hash);
							eprintln!("  Expected 66 characters, got {}.\n", inner_hash.len());
							eprintln!("To generate an inner hash, run:");
							eprintln!("  quantus-node key quantus --scheme wormhole\n");
							eprintln!("Then pass the 'Inner Hash' value as --rewards-inner-hash.");
							return Err(sc_cli::Error::Input("Invalid inner hash length".into()));
						}
						let bytes = hex::decode(hex_str).map_err(|_| {
							eprintln!(
								"Error: --rewards-inner-hash contains invalid hex characters.\n"
							);
							eprintln!("To generate an inner hash, run:");
							eprintln!("  quantus-node key quantus --scheme wormhole\n");
							eprintln!("Then pass the 'Inner Hash' value as --rewards-inner-hash.");
							sc_cli::Error::Input("Invalid hex characters".into())
						})?;
						let inner_bytes: [u8; 32] = bytes.try_into().map_err(|_| {
							sc_cli::Error::Input("Failed to convert inner hash to account".into())
						})?;
						let wormhole_address = AccountId32::from(
							qp_wormhole::derive_wormhole_address(inner_bytes).map_err(|_| {
								eprintln!(
									"Error: --rewards-inner-hash is not a canonical Poseidon digest.\n"
								);
								eprintln!("To generate an inner hash, run:");
								eprintln!("  quantus-node key quantus --scheme wormhole\n");
								eprintln!(
									"Then pass the 'Inner Hash' value as --rewards-inner-hash."
								);
								sc_cli::Error::Input("Non-canonical inner hash".into())
							})?,
						);
						log::info!(
							"⛏️ Rewards wormhole address: {}",
							wormhole_address.to_ss58check()
						);
						AccountId32::new(inner_bytes)
					},
					None =>
						if cli.run.shared_params.is_dev() {
							let treasury_account =
								quantus_runtime::configs::TreasuryPalletId::get()
									.into_account_truncating();
							log::info!(
								"⛏️ Using treasury address for rewards: {:?}",
								treasury_account
							);
							treasury_account
						} else if config.role.is_authority() {
							eprintln!(
								"Error: --rewards-inner-hash is required when running with --validator.\n"
							);
							eprintln!("To generate an inner hash, run:");
							eprintln!("  quantus-node key quantus --scheme wormhole\n");
							eprintln!("Then pass the 'Inner Hash' value as --rewards-inner-hash.");
							return Err(sc_cli::Error::Input("Missing --rewards-inner-hash".into()));
						} else {
							// unused for non-validator nodes, use zero placeholder.
							AccountId32::new([0u8; 32])
						},
				};

				// External mining only runs on authorities; fail fast instead of
				// silently ignoring the flags (matches --rewards-inner-hash above).
				if cli.miner_listen_port.is_some() && !config.role.is_authority() {
					eprintln!("Error: --miner-listen-port requires running with --validator.\n");
					return Err(sc_cli::Error::Input(
						"--miner-listen-port requires --validator".into(),
					));
				}
				if cli.miner_auth_token_file.is_some() && cli.miner_listen_port.is_none() {
					eprintln!(
						"Error: --miner-auth-token-file is only used with --miner-listen-port.\n"
					);
					return Err(sc_cli::Error::Input(
						"--miner-auth-token-file requires --miner-listen-port".into(),
					));
				}

				// Allow mining without peers if --dev or --force-authoring is set
				let allow_mining_without_peers = config.force_authoring;

				let public_batch_aggregator = public_batch_aggregator_config(&cli)?;

				log::info!("Using litep2p network backend (with Dilithium)");
				service::new_full::<sc_network::litep2p::Litep2pNetworkBackend>(
					config,
					rewards_account,
					cli.miner_listen_port,
					cli.miner_auth_token_file,
					cli.enable_peer_sharing,
					cli.sync_max_timeouts_before_drop,
					cli.sync_disable_major_sync_gating,
					cli.sync_block_request_timeout,
					allow_mining_without_peers,
					cli.max_tip_age,
					public_batch_aggregator,
				)
				.map_err(sc_cli::Error::Service)
			})
		},
	}
}

/// Translate the `--public-batch-*` flags into an aggregator configuration.
#[allow(clippy::result_large_err)]
fn public_batch_aggregator_config(
	cli: &Cli,
) -> sc_cli::Result<Option<crate::public_batch_aggregator::AggregatorConfig>> {
	use qp_wormhole_aggregator::pool::PoolLimits;
	use std::time::Duration;

	if !cli.public_batch_aggregator {
		return Ok(None);
	}
	let Some(address) = &cli.public_batch_aggregator_address else {
		eprintln!("Error: --public-batch-aggregator requires --public-batch-aggregator-address.\n");
		return Err(sc_cli::Error::Input("Missing --public-batch-aggregator-address".into()));
	};
	let (aggregator_address, _) =
		AccountId32::from_ss58check_with_version(address).map_err(|e| {
			eprintln!(
				"Error: --public-batch-aggregator-address is not a valid SS58 address: {e}\n"
			);
			sc_cli::Error::Input("Invalid --public-batch-aggregator-address".into())
		})?;
	if cli.public_batch_min_proofs == 0 ||
		cli.public_batch_min_proofs > pallet_wormhole::circuit_config::NUM_PRIVATE_BATCH_PROOFS
	{
		eprintln!(
			"Error: --public-batch-min-proofs must be between 1 and {}.\n",
			pallet_wormhole::circuit_config::NUM_PRIVATE_BATCH_PROOFS
		);
		return Err(sc_cli::Error::Input("Invalid --public-batch-min-proofs".into()));
	}

	// A proof can only settle while its block is still in `frame_system::BlockHash`.
	let acceptance_window_ms =
		u64::from(<quantus_runtime::configs::BlockHashCount as sp_core::Get<u32>>::get())
			.saturating_mul(quantus_runtime::TARGET_BLOCK_TIME_MS);
	let proof_expiry = cli
		.public_batch_proof_expiry
		.map(Duration::from_secs)
		.unwrap_or(Duration::from_millis(acceptance_window_ms));

	let pool_limits =
		PoolLimits { max_proofs: cli.public_batch_pool_max_proofs, ..PoolLimits::default() };

	Ok(Some(crate::public_batch_aggregator::AggregatorConfig {
		aggregator_address,
		min_proofs: cli.public_batch_min_proofs,
		max_wait: Duration::from_secs(cli.public_batch_max_wait),
		reprove_after: Duration::from_secs(cli.public_batch_reprove_after),
		proof_expiry,
		pool_limits,
	}))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		cli::QuantusAddressType,
		tests::data::quantus_key_test_data::{
			EXPECTED_PUBLIC_KEY_HEX, EXPECTED_SECRET_KEY_HEX, TEST_ADDRESS, TEST_ADDRESS_HD_0,
			TEST_ADDRESS_HD_1, TEST_MNEMONIC, TEST_SEED_HEX, TEST_WORMHOLE_ADDRESS,
			TEST_WORMHOLE_PREIMAGE,
		},
	};

	#[test]
	fn public_batch_aggregator_is_off_by_default() {
		use clap::Parser;

		let cli = crate::cli::Cli::try_parse_from(["quantus-node", "--validator"]).expect("parse");
		assert!(public_batch_aggregator_config(&cli).expect("config").is_none());
	}

	#[test]
	fn public_batch_aggregator_flags_build_config() {
		use clap::Parser;

		let cli = crate::cli::Cli::try_parse_from([
			"quantus-node",
			"--public-batch-aggregator",
			"--public-batch-aggregator-address",
			TEST_ADDRESS,
			"--public-batch-min-proofs",
			"4",
			"--public-batch-max-wait",
			"30",
			"--public-batch-proof-expiry",
			"600",
			"--public-batch-pool-max-proofs",
			"256",
		])
		.expect("parse");
		let config = public_batch_aggregator_config(&cli).expect("config").expect("enabled");
		assert_eq!(
			config
				.aggregator_address
				.to_ss58check_with_version(Ss58AddressFormat::custom(189)),
			TEST_ADDRESS
		);
		assert_eq!(config.min_proofs, 4);
		assert_eq!(config.max_wait, std::time::Duration::from_secs(30));
		assert_eq!(config.proof_expiry, std::time::Duration::from_secs(600));
		assert_eq!(config.pool_limits.max_proofs, 256);
	}

	#[test]
	fn public_batch_proof_expiry_defaults_to_acceptance_window() {
		use clap::Parser;

		let cli = crate::cli::Cli::try_parse_from([
			"quantus-node",
			"--public-batch-aggregator",
			"--public-batch-aggregator-address",
			TEST_ADDRESS,
		])
		.expect("parse");
		let config = public_batch_aggregator_config(&cli).expect("config").expect("enabled");
		let window_blocks =
			u64::from(<quantus_runtime::configs::BlockHashCount as sp_core::Get<u32>>::get());
		assert_eq!(
			config.proof_expiry,
			std::time::Duration::from_millis(window_blocks * quantus_runtime::TARGET_BLOCK_TIME_MS)
		);
	}

	#[test]
	fn public_batch_aggregator_requires_address() {
		use clap::Parser;

		let cli = crate::cli::Cli::try_parse_from(["quantus-node", "--public-batch-aggregator"])
			.expect("parse");
		assert!(public_batch_aggregator_config(&cli).is_err());

		// The policy flags are only meaningful with the aggregator enabled.
		assert!(crate::cli::Cli::try_parse_from([
			"quantus-node",
			"--validator",
			"--public-batch-min-proofs",
			"4"
		])
		.is_err());
	}

	#[test]
	fn public_batch_min_proofs_is_bounded_by_batch_size() {
		use clap::Parser;

		let too_many = (pallet_wormhole::circuit_config::NUM_PRIVATE_BATCH_PROOFS + 1).to_string();
		let cli = crate::cli::Cli::try_parse_from([
			"quantus-node",
			"--public-batch-aggregator",
			"--public-batch-aggregator-address",
			TEST_ADDRESS,
			"--public-batch-min-proofs",
			&too_many,
		])
		.expect("parse");
		assert!(public_batch_aggregator_config(&cli).is_err());
	}

	#[test]
	fn force_authoring_flag_is_parsed() {
		use clap::Parser;
		use sc_cli::CliConfiguration;

		let with_flag =
			crate::cli::Cli::try_parse_from(["quantus-node", "--validator", "--force-authoring"])
				.expect("parse --force-authoring");
		assert!(with_flag.run.force_authoring);
		assert!(with_flag.run.force_authoring().expect("force_authoring"));

		let without_flag = crate::cli::Cli::try_parse_from(["quantus-node", "--validator"])
			.expect("parse --validator");
		assert!(!without_flag.run.force_authoring);
		assert!(!without_flag.run.force_authoring().expect("force_authoring"));
	}

	#[test]
	fn dev_implies_force_authoring() {
		use clap::Parser;
		use sc_cli::CliConfiguration;

		let cli = crate::cli::Cli::try_parse_from(["quantus-node", "--dev"]).expect("parse --dev");
		assert!(cli.run.force_authoring().expect("force_authoring"));
	}

	#[test]
	fn take_trimmed_secret_returns_trimmed_and_rejects_whitespace_only() {
		let secret = take_trimmed_secret(String::from("  secret-phrase\n")).expect("non-empty");
		assert_eq!(secret.as_str(), "secret-phrase");
		assert!(take_trimmed_secret(String::from("   \n")).is_none());
	}

	/// Master secrets must never travel through argv: the argument vector is
	/// world-readable via /proc/<pid>/cmdline, recorded in shell history, and
	/// captured by process-accounting/audit logs.
	#[test]
	fn secrets_are_not_accepted_as_command_line_values() {
		use clap::Parser;
		assert!(
			crate::cli::Cli::try_parse_from([
				"quantus-node",
				"key",
				"quantus",
				"--seed",
				TEST_SEED_HEX,
			])
			.is_err(),
			"--seed must not accept an inline secret value"
		);
		assert!(
			crate::cli::Cli::try_parse_from([
				"quantus-node",
				"key",
				"quantus",
				"--words",
				TEST_MNEMONIC,
			])
			.is_err(),
			"--words must not accept an inline secret value"
		);
	}

	/// A caller-supplied mnemonic is already known to the caller; echoing it back
	/// into stdout needlessly persists it in terminal capture or redirected output.
	/// Only newly generated phrases (which would otherwise be lost) may be printed.
	#[test]
	fn provided_mnemonic_is_not_echoed_back() {
		let mnemonic = TEST_MNEMONIC.to_string();
		let standard = generate_quantus_key(
			QuantusAddressType::Standard,
			None,
			Some(mnemonic.clone()),
			0,
			true,
		)
		.unwrap();
		assert!(
			standard.secret_phrase.is_none(),
			"caller-supplied mnemonic must not be echoed back (standard)"
		);

		let wormhole =
			generate_quantus_key(QuantusAddressType::Wormhole, None, Some(mnemonic), 0, false)
				.unwrap();
		assert!(
			wormhole.secret_phrase.is_none(),
			"caller-supplied mnemonic must not be echoed back (wormhole)"
		);
	}

	#[test]
	fn test_generate_quantus_key_standard_new_mnemonic() {
		// Test generating a standard address with a new mnemonic
		let result = generate_quantus_key(QuantusAddressType::Standard, None, None, 0, false);
		assert!(result.is_ok());
		assert!(result.unwrap().secret_phrase.is_some());
	}

	#[test]
	fn test_generate_quantus_key_standard_from_mnemonic() {
		// Test generating a standard address from a provided mnemonic
		let mnemonic =
            "legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth useful legal winner thank year wave sausage worth title"
                .to_string();
		let result = generate_quantus_key(
			QuantusAddressType::Standard,
			None,
			Some(mnemonic.clone()),
			0,
			true,
		);
		assert!(result.is_ok());
		let details = result.unwrap();
		// Caller-supplied mnemonics are never echoed back.
		assert_eq!(details.secret_phrase, None);
	}

	#[test]
	fn test_generate_quantus_key_standard_from_seed() {
		// Test generating a standard address from a provided seed (0x prefixed and not)
		let seed_hex_no_prefix = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(); // 128 hex chars
		let seed_hex_with_prefix = format!("0x{}", seed_hex_no_prefix);

		let result_no_prefix = generate_quantus_key(
			QuantusAddressType::Standard,
			Some(seed_hex_no_prefix.clone()),
			None,
			0,
			true,
		);
		assert!(result_no_prefix.is_ok());
		let details_no_prefix = result_no_prefix.unwrap();
		assert_eq!(details_no_prefix.seed_hex, seed_hex_with_prefix); // Output is always 0x prefixed
		assert!(details_no_prefix.secret_phrase.is_none());

		let result_with_prefix = generate_quantus_key(
			QuantusAddressType::Standard,
			Some(seed_hex_with_prefix.clone()),
			None,
			0,
			true,
		);
		assert!(result_with_prefix.is_ok());
		let details_with_prefix = result_with_prefix.unwrap();
		assert_eq!(details_with_prefix.seed_hex, seed_hex_with_prefix);
		assert!(details_with_prefix.secret_phrase.is_none());
	}

	#[test]
	fn test_generate_quantus_key_wormhole() {
		// Test generating a wormhole address
		let result = generate_quantus_key(QuantusAddressType::Wormhole, None, None, 0, false);
		assert!(result.is_ok());
		let details = result.unwrap();
		assert!(details.public_key_hex.starts_with("0x"));
		assert!(details.secret_key_hex.starts_with("0x"));
		assert_eq!(details.seed_hex, "N/A (Wormhole)");
		assert!(details.secret_phrase.is_some());
		assert!(
			AccountId32::from_ss58check_with_version(&details.address).is_ok(),
			"Generated address should be valid SS58: {}",
			details.address
		);
	}

	#[test]
	fn test_generate_quantus_key_invalid_seed_length() {
		// Test error handling for invalid seed length
		let seed = Some("0123456789abcdef".to_string()); // Too short (16 chars, expected 128)
		let result = generate_quantus_key(QuantusAddressType::Standard, seed, None, 0, true);
		assert!(result.is_err());
		if let Err(e) = result {
			assert_eq!(format!("{:?}", e), "Input(\"Invalid hex seed length\")");
		}
	}

	#[test]
	fn test_generate_quantus_key_invalid_seed_format() {
		// Test error handling for invalid seed format (non-hex characters)
		// Ensure the string is 128 chars long but contains an invalid hex char.
		let seed = Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdeg0123456789abcdef".to_string()); // Contains 'g', now 128 chars
		let result = generate_quantus_key(QuantusAddressType::Standard, seed, None, 0, true);
		assert!(result.is_err());
		if let Err(e) = result {
			assert_eq!(format!("{:?}", e), "Input(\"Invalid hex seed format\")");
		}
	}

	#[test]
	fn test_generate_quantus_key_standard_known_values() {
		let mnemonic = TEST_MNEMONIC.to_string();
		let expected_seed_hex = TEST_SEED_HEX.to_string();
		let expected_address = TEST_ADDRESS.to_string();
		let expected_public_key_hex = EXPECTED_PUBLIC_KEY_HEX.to_string();
		let expected_secret_key_hex = EXPECTED_SECRET_KEY_HEX.to_string();

		let result = generate_quantus_key(
			QuantusAddressType::Standard,
			None,
			Some(mnemonic.clone()),
			0,
			true,
		);
		assert!(result.is_ok());
		let details = result.unwrap();

		assert_eq!(details.secret_phrase, None);
		assert_eq!(details.seed_hex, expected_seed_hex.clone());
		assert_eq!(details.address, expected_address.clone());
		assert_eq!(details.public_key_hex, expected_public_key_hex.clone());
		assert_eq!(details.secret_key_hex, expected_secret_key_hex.clone());

		let result = generate_quantus_key(
			QuantusAddressType::Standard,
			Some(expected_seed_hex.clone()),
			None,
			0,
			true,
		);
		assert!(result.is_ok());
		let details = result.unwrap();

		assert_eq!(details.seed_hex, expected_seed_hex);
		assert_eq!(details.address, expected_address);
		assert_eq!(details.public_key_hex, expected_public_key_hex);
		assert_eq!(details.secret_key_hex, expected_secret_key_hex);
	}

	#[test]
	fn test_generate_quantus_key_standard_hd_derivation_changes_seed_and_key() {
		let mnemonic = TEST_MNEMONIC.to_string();
		// Master (no derivation)
		let master = generate_quantus_key(
			QuantusAddressType::Standard,
			None,
			Some(mnemonic.clone()),
			0,
			true,
		)
		.unwrap();

		// Derived index 0
		let child0 = generate_quantus_key(
			QuantusAddressType::Standard,
			None,
			Some(mnemonic.clone()),
			0,
			false,
		)
		.unwrap();

		// Derived index 1
		let child1 = generate_quantus_key(
			QuantusAddressType::Standard,
			None,
			Some(mnemonic.clone()),
			1,
			false,
		)
		.unwrap();

		assert_eq!(master.address, TEST_ADDRESS);
		assert_eq!(child0.address, TEST_ADDRESS_HD_0);
		assert_eq!(child1.address, TEST_ADDRESS_HD_1);
	}

	#[test]
	fn test_derive_wormhole_from_mnemonic_known_values() {
		let path = format!("m/44'/{QUANTUS_WORMHOLE_CHAIN_ID}/0'/0'/0'");
		let mut pair = WormholePair::zeroed();
		derive_wormhole_from_mnemonic(TEST_MNEMONIC, None, &path, &mut pair).unwrap();

		let wormhole_address = WormholeAddress(H256::from(*pair.address()));
		let account_id = wormhole_address.into_account();

		assert_eq!(
			account_id.to_ss58check_with_version(Ss58AddressFormat::custom(189)),
			TEST_WORMHOLE_ADDRESS
		);
		assert_eq!(hex::encode(pair.first_hash()), TEST_WORMHOLE_PREIMAGE);
	}
}
