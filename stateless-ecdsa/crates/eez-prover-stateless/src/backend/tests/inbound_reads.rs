use super::*;
use alloy_consensus::BlockBody;
use alloy_eips::eip2935::HISTORY_STORAGE_ADDRESS;
use alloy_primitives::{bytes, keccak256};
use eez_primitives::{SYSTEM_ADDRESS, SystemTransaction};
use reth_trie_common::{HashBuilder, Nibbles, TrieAccount, proof::ProofRetainer};

#[test]
fn reads_replay_at_their_checkpoint_and_authenticate_the_witness() {
    let (deployed, undeployed) = (Address::repeat_byte(0x34), Address::repeat_byte(0x35));
    // Stands in for `computeCrossChainProxyAddress`: an address is its own proxy.
    let manager = bytes!("6004355f5260205ff3");
    let write = bytes!("60015f5500");
    let caller = bytes!("335f5260205ff3");
    let caller_code_hash = bytes!("333f5f5260205ff3");
    let gas_left = bytes!("5a5f5260205ff3");
    let parent_hash = bytes!("4360019003405f5260205ff3");
    let manager_balance = bytes!("734200000000000000000000000000000000000007315f5260205ff3");
    let contracts = [
        (EEZL2_ADDRESS, manager),
        (Address::repeat_byte(0x21), write),
        (Address::repeat_byte(0x22), caller),
        (Address::repeat_byte(0x23), caller_code_hash),
        (Address::repeat_byte(0x24), gas_left),
        (Address::repeat_byte(0x25), parent_hash),
        (Address::repeat_byte(0x26), manager_balance),
    ];
    let delivery = SystemTransaction {
        chain_id: 1,
        source_hash: B256::repeat_byte(0x11),
        gas_limit: eez_primitives::SYSTEM_TX_GAS_CAP,
        to: EEZL2_ADDRESS,
        value: U256::from(13),
        input: Bytes::from_static(&[0xc3, 0xfb, 0x5f, 0x3d]),
    };
    let mut accounts = contracts
        .iter()
        .map(|(address, code)| {
            let code_hash = keccak256(code);
            (
                *address,
                TrieAccount {
                    code_hash,
                    ..Default::default()
                },
            )
        })
        .collect::<Vec<_>>();
    // The read never runs its sender's code, so the witness omits it.
    accounts.push((
        deployed,
        TrieAccount {
            nonce: 1,
            code_hash: B256::repeat_byte(0xcc),
            ..Default::default()
        },
    ));
    let absent = [
        Address::ZERO,
        HISTORY_STORAGE_ADDRESS,
        SYSTEM_ADDRESS,
        undeployed,
    ];
    let targets = accounts
        .iter()
        .map(|(address, _)| *address)
        .chain(absent)
        .map(|address| Nibbles::unpack(keccak256(address)))
        .collect();
    accounts.sort_unstable_by_key(|(address, _)| keccak256(address));
    let mut trie = HashBuilder::default().with_proof_retainer(ProofRetainer::new(targets));
    for (address, account) in accounts {
        trie.add_leaf(
            Nibbles::unpack(keccak256(address)),
            &alloy_rlp::encode(account),
        );
    }
    let parent = Header {
        number: 1,
        state_root: trie.root(),
        ..Default::default()
    };
    let anchor = BlockAnchor {
        number: 1,
        hash: parent.hash_slow(),
        state_root: parent.state_root,
    };
    let witness = ExecutionWitness {
        state: trie.take_proof_nodes().into_inner().into_values().collect(),
        codes: contracts.iter().map(|(_, code)| code.clone()).collect(),
        headers: vec![alloy_rlp::encode(&parent).into()],
        ..Default::default()
    };
    let block = Block {
        header: Header {
            number: 2,
            parent_hash: anchor.hash,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(7),
            excess_blob_gas: Some(0),
            ..Default::default()
        },
        body: BlockBody {
            transactions: vec![delivery.into()],
            ..Default::default()
        },
    };
    let mut config = fixture_chain_config();
    config.osaka_time = Some(0);
    let backend = Backend::new(config, TEST_SYSTEM_ADDRESS);
    let replay = |witness: &ExecutionWitness, reads: &[InboundRead]| {
        reads::execute_reads(
            &backend.evm_config,
            anchor,
            block.clone(),
            witness.clone(),
            reads,
        )
    };
    let read = |at, source_address, contract: usize| InboundRead {
        at,
        source_address,
        source_rollup_id: 0,
        target_address: contracts[contract].0,
        data: Bytes::new(),
        return_data: Bytes::new(),
    };

    let (before, after) = (CheckpointAt::PreExecution, CheckpointAt::Transaction(0));
    let mut reads = [
        read(after, deployed, 6),
        read(before, deployed, 6),
        read(before, deployed, 2),
        read(before, undeployed, 3),
        read(before, undeployed, 4),
        read(before, undeployed, 5),
    ];
    let expected = [
        B256::with_last_byte(13),
        B256::ZERO,
        deployed.into_word(),
        // The call's nonce bump gives the undeployed proxy an account.
        alloy_primitives::KECCAK256_EMPTY,
        // All 30M less intrinsic gas and GAS itself, above Osaka's transaction cap.
        U256::from(30_000_000 - 21_000 - 2).into(),
        anchor.hash,
    ]
    .map(|word| Bytes::from(word.0));
    for (read, return_data) in reads.iter_mut().zip(&expected) {
        read.return_data.clone_from(return_data);
    }
    assert_eq!(replay(&witness, &reads).unwrap(), expected);

    let rejection = |witness: &ExecutionWitness, read| match replay(witness, &[read]) {
        Err(ValidationError::Rejected(reason)) => reason,
        other => panic!("expected a rejection, got {other:?}"),
    };
    let failed_read = |read| match replay(&witness, &[read]) {
        Err(ValidationError::ReadRejected { index: 0, reason }) => reason,
        other => panic!("expected read 0 to be named, got {other:?}"),
    };
    assert!(failed_read(read(before, deployed, 1)).contains("failed: StateChangeDuringStaticCall"));

    assert!(failed_read(read(before, deployed, 2)).contains("claimed data"));

    let get = || reads[2].clone();
    let mut forged = witness.clone();
    forged.headers.insert(0, alloy_rlp::encode(&parent).into());
    assert!(rejection(&forged, get()).contains("do not chain"));
    forged = witness.clone();
    forged.codes.clear();
    assert!(rejection(&forged, get()).contains("not found"));
    forged = witness.clone();
    forged.state.clear();
    rejection(&forged, get());
}
