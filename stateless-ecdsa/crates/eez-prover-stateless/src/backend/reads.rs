//! Replay of L1-to-L2 reads inside a validated block.
//!
//! Stateless keeps its witness database private and returns no state at a
//! checkpoint, so this re-executes the block's prefix over its own.

use std::collections::BTreeMap;

use alloy_consensus::Header;
use alloy_primitives::{Address, B256, Bytes, U256, keccak256, map::B256IndexMap};
use alloy_rpc_types_debug::ExecutionWitness;
use alloy_sol_types::SolCall as _;
use eez_primitives::Block;
use eez_proof_signer::EEZL2_ADDRESS;
use eez_proof_signer::validate::{BlockAnchor, CheckpointAt, InboundRead, ValidationError};
use eez_protocol::abi::computeCrossChainProxyAddressCall;
use eez_prover_evm::EezEvmConfig;
use reth_evm::{ConfigureEvm as _, execute::BlockExecutor as _};
use reth_primitives_traits::RecoveredBlock;
use revm::context_interface::result::ExecutionResult;
use revm::database::State;
use revm::{Database, bytecode::Bytecode, state::AccountInfo};
use tries::{WitnessDbError, default::StatelessSparseTrie};

/// The block's parent state, as its witness proves it.
#[derive(Debug)]
struct WitnessState {
    trie: StatelessSparseTrie,
    codes: B256IndexMap<Bytes>,
    block_hashes: BTreeMap<u64, B256>,
}

impl WitnessState {
    /// Authenticate `witness` against the validated `parent`: a block served from
    /// the cache leaves the witness it was submitted with unchecked.
    fn new(parent: BlockAnchor, witness: ExecutionWitness) -> Result<Self, ValidationError> {
        let mut block_hashes = BTreeMap::new();
        let mut expected_hash = parent.hash;
        for encoded in witness.headers.iter().rev() {
            if keccak256(encoded) != expected_hash {
                return Err(ValidationError::Rejected(format!(
                    "read witness headers do not chain to parent block {}",
                    parent.number,
                )));
            }
            let header = alloy_rlp::decode_exact::<Header>(encoded).map_err(rejected)?;
            block_hashes.insert(header.number, expected_hash);
            expected_hash = header.parent_hash;
        }
        let (trie, codes) =
            StatelessSparseTrie::new(witness, parent.state_root).map_err(rejected)?;
        Ok(Self {
            trie,
            codes,
            block_hashes,
        })
    }
}

impl Database for WitnessState {
    type Error = WitnessDbError;

    fn basic(&mut self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        Ok(self.trie.account(address)?.map(|account| AccountInfo {
            balance: account.balance,
            nonce: account.nonce,
            code_hash: account.code_hash,
            code: None,
            account_id: None,
        }))
    }

    fn storage(&mut self, address: Address, slot: U256) -> Result<U256, Self::Error> {
        self.trie.storage(address, slot)
    }

    fn code_by_hash(&mut self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        self.codes
            .get(&code_hash)
            .map(|code| Bytecode::new_raw(code.clone()))
            .ok_or_else(|| {
                WitnessDbError::TrieWitness(format!("bytecode for {code_hash} not found"))
            })
    }

    fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
        self.block_hashes
            .get(&number)
            .copied()
            .ok_or(WitnessDbError::StateNotFound(number))
    }
}

/// Execute each read on the state at its checkpoint of `block`, a validated
/// child of `parent`, and return their return data in order.
pub(super) fn execute_reads(
    evm_config: &EezEvmConfig,
    parent: BlockAnchor,
    block: Block,
    witness: ExecutionWitness,
    reads: &[InboundRead],
) -> Result<Vec<Bytes>, ValidationError> {
    let block = RecoveredBlock::try_recover(block).map_err(rejected)?;
    let mut state = State::builder()
        .with_database(WitnessState::new(parent, witness)?)
        .build();
    let mut executor = evm_config
        .executor_for_block(&mut state, block.sealed_block())
        .map_err(rejected)?;
    executor.apply_pre_execution_changes().map_err(rejected)?;

    let mut ordered = reads.iter().enumerate().collect::<Vec<_>>();
    ordered.sort_by_key(|(_, read)| read.at);
    let mut transactions = block.transactions_recovered().enumerate().peekable();
    let mut results = vec![Bytes::new(); reads.len()];
    for (index, read) in ordered {
        while let Some((_, transaction)) =
            transactions.next_if(|(position, _)| CheckpointAt::Transaction(*position) <= read.at)
        {
            executor
                .execute_transaction(transaction)
                .map_err(rejected)?;
        }
        let evm = executor.evm_mut();
        let proxy = computeCrossChainProxyAddressCall {
            originalAddress: read.source_address,
            originalRollupId: read.source_rollup_id,
        };
        let proxy = evm.execute_read(Address::ZERO, EEZL2_ADDRESS, proxy.abi_encode().into());
        let proxy = computeCrossChainProxyAddressCall::abi_decode_returns(&returned(index, proxy)?)
            .map_err(rejected)?;
        let result = evm.execute_read(proxy, read.target_address, read.data.clone());
        let result = returned(index, result)?;
        // A mismatch fails now: kept outputs stay within what the batch claimed.
        if result != read.return_data {
            return Err(ValidationError::ReadRejected {
                index,
                reason: "does not return its claimed data".to_owned(),
            });
        }
        results[index] = result;
    }
    Ok(results)
}

/// Return data of a successful call made for read `index`.
fn returned(
    index: usize,
    result: Result<ExecutionResult, impl std::fmt::Display>,
) -> Result<Bytes, ValidationError> {
    let reason = match result.map_err(rejected)? {
        ExecutionResult::Success { output, .. } => return Ok(output.into_data()),
        ExecutionResult::Revert { .. } => "Revert".to_owned(),
        ExecutionResult::Halt { reason, .. } => format!("{reason:?}"),
    };
    Err(ValidationError::ReadRejected {
        index,
        reason: format!("failed: {reason}"),
    })
}

fn rejected(error: impl std::fmt::Display) -> ValidationError {
    ValidationError::Rejected(format!("stateless read replay rejected: {error}"))
}
