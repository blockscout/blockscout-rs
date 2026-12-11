# ENVs — `config/full-testnet`

AMB/Omnibridge and the classic xDai bridge, both between Sepolia and Chiado, plus OP Stack native interop (Lagoon) between OP Sepolia and Unichain Sepolia. The AMB entry is identical to the testnet pair in `config/omnibridge` (`chains-testnet.json` / `bridges-testnet.json`); the xDai entry has no `config/omnibridge` counterpart. The OP interop chains and bridge are identical to the testnet set in `config/op-interop` (`chains-testnet.json` / `bridges-testnet.json`), whose [ENVs.md](../op-interop/ENVs.md#testnet-set) has the on-chain evidence behind them.

Grammar, merge semantics, field reference and traps: [`config/ENVs.md`](../ENVs.md). Here — only this set's variables, with their actual values, in two interchangeable forms per entity: one JSON variable, or one variable per field.

Every block below stands alone. Copy a chain block to add that chain, a bridge block to add that bridge, a contract block to add one contract version, or a single line for a pinpoint change.

| Chain | Name | RPC providers |
| --- | --- | --- |
| `11155111` | Sepolia | `tenderly`, `ethpandaops` |
| `10200` | Chiado | `gateway_archive`, `gnosis_official`, `ankr` |
| `11155420` | OP Sepolia | `public` |
| `1301` | Unichain Sepolia | `public` |

| Bridge | Name | `type` / `indexer_type` | Contracts |
| --- | --- | --- | --- |
| `1001` | AMB/Omnibridge | `amb` / `amb` | 4 |
| `1003` | xDai Bridge (testnet) | `xdai` / `xdai` | 3 |
| `1004` | OP Interop (OP Sepolia/Unichain Sepolia) | `op_interop` / `op_interop` | 8 |

| Cluster | `home_chain_id` | `bridge_ids` | Defined in |
| --- | --- | --- | --- |
| `sepolia` | `11155111` | all | `clusters.json` |
| `chiado` | `10200` | `1001`, `1003` | `clusters.json` |
| `op-sepolia` | `11155420` | `1004` | `clusters.json` |
| `unichain-sepolia` | `1301` | `1004` | `clusters.json` |
| `multichain` | — | all | `clusters.json` |

## Config files

```bash
INTERCHAIN_INDEXER__CHAINS_CONFIG=config/full-testnet/chains.json
INTERCHAIN_INDEXER__BRIDGES_CONFIG=config/full-testnet/bridges.json
INTERCHAIN_INDEXER__CLUSTERS_CONFIG=config/full-testnet/clusters.json  # optional
```

Without `INTERCHAIN_INDEXER__CLUSTERS_CONFIG` the `sepolia`, `chiado`,
`op-sepolia`, `unichain-sepolia` and `multichain` clusters are not loaded;
clusters then come only from the environment (see [Clusters](#clusters)).

`INTERCHAIN_INDEXER__OP_INTEROP_INDEXER__BATCH_SIZE` stays at its default
`500`: Unichain Sepolia's RPC refuses an `eth_getLogs` range above 1000
blocks, so do not raise it past `1000`.

The public OP Sepolia and Unichain Sepolia RPCs enforce per-IP quotas per
calendar minute (OP Sepolia: 300 calls; Unichain Sepolia: 1000 calls plus 100
`eth_getLogs`). A deployment of this set and one of the `config/op-interop`
testnet set behind the same egress IP share them. See the testnet set in
`config/op-interop/ENVs.md` for the measured quotas and the indexer's load.

## Chains

### Chain `11155111` — Sepolia

One variable:

```bash
INTERCHAIN_INDEXER_CHAINS__11155111='{"name":"Sepolia","icon":"https://blockscout-icons.s3.us-east-1.amazonaws.com/ethereum.svg","explorer":{"url":"https://eth-sepolia.blockscout.com"},"rpcs":[{"tenderly":{"url":"https://sepolia.gateway.tenderly.co"},"ethpandaops":{"url":"https://rpc.sepolia.ethpandaops.io"}}]}'
```

Field by field:

```bash
INTERCHAIN_INDEXER_CHAINS__11155111__NAME=Sepolia
INTERCHAIN_INDEXER_CHAINS__11155111__ICON=https://blockscout-icons.s3.us-east-1.amazonaws.com/ethereum.svg
INTERCHAIN_INDEXER_CHAINS__11155111__EXPLORER__URL=https://eth-sepolia.blockscout.com
# rpc provider "tenderly"
INTERCHAIN_INDEXER_CHAINS__11155111__RPCS__TENDERLY__URL=https://sepolia.gateway.tenderly.co
# rpc provider "ethpandaops"
INTERCHAIN_INDEXER_CHAINS__11155111__RPCS__ETHPANDAOPS__URL=https://rpc.sepolia.ethpandaops.io
```

### Chain `10200` — Chiado

One variable:

```bash
INTERCHAIN_INDEXER_CHAINS__10200='{"name":"Chiado","icon":"https://blockscout-icons.s3.us-east-1.amazonaws.com/gnosis.svg","explorer":{"url":"https://gnosis-chiado.blockscout.com/"},"rpcs":[{"gateway_archive":{"url":"https://rpc.chiado.gnosis.gateway.fm"},"gnosis_official":{"url":"https://rpc.chiadochain.net"},"ankr":{"url":"https://rpc.ankr.com/gnosis_testnet"}}]}'
```

Field by field:

```bash
INTERCHAIN_INDEXER_CHAINS__10200__NAME=Chiado
INTERCHAIN_INDEXER_CHAINS__10200__ICON=https://blockscout-icons.s3.us-east-1.amazonaws.com/gnosis.svg
INTERCHAIN_INDEXER_CHAINS__10200__EXPLORER__URL=https://gnosis-chiado.blockscout.com/
# rpc provider "gateway_archive"
INTERCHAIN_INDEXER_CHAINS__10200__RPCS__GATEWAY_ARCHIVE__URL=https://rpc.chiado.gnosis.gateway.fm
# rpc provider "gnosis_official"
INTERCHAIN_INDEXER_CHAINS__10200__RPCS__GNOSIS_OFFICIAL__URL=https://rpc.chiadochain.net
# rpc provider "ankr"
INTERCHAIN_INDEXER_CHAINS__10200__RPCS__ANKR__URL=https://rpc.ankr.com/gnosis_testnet
```

### Chain `11155420` — OP Sepolia

One variable:

```bash
INTERCHAIN_INDEXER_CHAINS__11155420='{"name":"OP Sepolia","icon":"https://blockscout-icons.s3.us-east-1.amazonaws.com/optimism.svg","explorer":{"url":"https://testnet-explorer.optimism.io"},"rpcs":[{"public":{"url":"https://sepolia.optimism.io","max_rps":5}}]}'
```

Field by field:

```bash
INTERCHAIN_INDEXER_CHAINS__11155420__NAME='OP Sepolia'
INTERCHAIN_INDEXER_CHAINS__11155420__ICON=https://blockscout-icons.s3.us-east-1.amazonaws.com/optimism.svg
INTERCHAIN_INDEXER_CHAINS__11155420__EXPLORER__URL=https://testnet-explorer.optimism.io
# rpc provider "public"
INTERCHAIN_INDEXER_CHAINS__11155420__RPCS__PUBLIC__URL=https://sepolia.optimism.io
INTERCHAIN_INDEXER_CHAINS__11155420__RPCS__PUBLIC__MAX_RPS=5
```

### Chain `1301` — Unichain Sepolia

One variable:

```bash
INTERCHAIN_INDEXER_CHAINS__1301='{"name":"Unichain Sepolia","icon":"https://blockscout-icons.s3.us-east-1.amazonaws.com/unichain.svg","explorer":{"url":"https://unichain-sepolia.blockscout.com"},"rpcs":[{"public":{"url":"https://sepolia.unichain.org","max_rps":5}}]}'
```

Field by field:

```bash
INTERCHAIN_INDEXER_CHAINS__1301__NAME='Unichain Sepolia'
INTERCHAIN_INDEXER_CHAINS__1301__ICON=https://blockscout-icons.s3.us-east-1.amazonaws.com/unichain.svg
INTERCHAIN_INDEXER_CHAINS__1301__EXPLORER__URL=https://unichain-sepolia.blockscout.com
# rpc provider "public"
INTERCHAIN_INDEXER_CHAINS__1301__RPCS__PUBLIC__URL=https://sepolia.unichain.org
INTERCHAIN_INDEXER_CHAINS__1301__RPCS__PUBLIC__MAX_RPS=5
```

## Bridges

### Bridge `1001` — AMB/Omnibridge

One variable — all 4 contracts included, since `contracts` is replaced wholesale:

<details>
<summary><code>INTERCHAIN_INDEXER_BRIDGES__1001</code> — 11266 chars (ABIs included)</summary>

```bash
INTERCHAIN_INDEXER_BRIDGES__1001='{"name":"AMB/Omnibridge","type":"amb","indexer_type":"amb","enabled":true,"api_url":null,"ui_url":null,"docs_url":"https://docs.gnosischain.com/bridges/About%20Token%20Bridges/amb-bridge","contracts":[{"chain_id":11155111,"address":"0xf2546d6648bd2af6a008a7e7c1542bb240329e11","version":6,"started_at_block":5272294,"kind":"amb_proxy","abi":"[{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"messageId\",\"type\":\"bytes32\"},{\"indexed\":false,\"name\":\"encodedData\",\"type\":\"bytes\"}],\"name\":\"UserRequestForAffirmation\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"sender\",\"type\":\"address\"},{\"indexed\":true,\"name\":\"executor\",\"type\":\"address\"},{\"indexed\":true,\"name\":\"messageId\",\"type\":\"bytes32\"},{\"indexed\":false,\"name\":\"status\",\"type\":\"bool\"}],\"name\":\"RelayedMessage\",\"type\":\"event\"}]"},{"chain_id":11155111,"address":"0x63e47c5e3303dddcaf3b404b1ccf9eb633652e9e","version":6,"started_at_block":5272539,"kind":"omnibridge_mediator","abi":"[{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"internalType\":\"bytes32\",\"name\":\"messageId\",\"type\":\"bytes32\"},{\"indexed\":false,\"internalType\":\"address\",\"name\":\"token\",\"type\":\"address\"},{\"indexed\":false,\"internalType\":\"address\",\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"internalType\":\"uint256\",\"name\":\"value\",\"type\":\"uint256\"}],\"name\":\"FailedMessageFixed\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"internalType\":\"address\",\"name\":\"nativeToken\",\"type\":\"address\"},{\"indexed\":true,\"internalType\":\"address\",\"name\":\"bridgedToken\",\"type\":\"address\"}],\"name\":\"NewTokenRegistered\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"internalType\":\"address\",\"name\":\"token\",\"type\":\"address\"},{\"indexed\":true,\"internalType\":\"address\",\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"internalType\":\"uint256\",\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":true,\"internalType\":\"bytes32\",\"name\":\"messageId\",\"type\":\"bytes32\"}],\"name\":\"TokensBridged\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"internalType\":\"address\",\"name\":\"token\",\"type\":\"address\"},{\"indexed\":true,\"internalType\":\"address\",\"name\":\"sender\",\"type\":\"address\"},{\"indexed\":false,\"internalType\":\"uint256\",\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":true,\"internalType\":\"bytes32\",\"name\":\"messageId\",\"type\":\"bytes32\"}],\"name\":\"TokensBridgingInitiated\",\"type\":\"event\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"string\",\"name\":\"_name\",\"type\":\"string\"},{\"internalType\":\"string\",\"name\":\"_symbol\",\"type\":\"string\"},{\"internalType\":\"uint8\",\"name\":\"_decimals\",\"type\":\"uint8\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"}],\"name\":\"deployAndHandleBridgedTokens\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"string\",\"name\":\"_name\",\"type\":\"string\"},{\"internalType\":\"string\",\"name\":\"_symbol\",\"type\":\"string\"},{\"internalType\":\"uint8\",\"name\":\"_decimals\",\"type\":\"uint8\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"},{\"internalType\":\"bytes\",\"name\":\"_data\",\"type\":\"bytes\"}],\"name\":\"deployAndHandleBridgedTokensAndCall\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"}],\"name\":\"handleBridgedTokens\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"},{\"internalType\":\"bytes\",\"name\":\"_data\",\"type\":\"bytes\"}],\"name\":\"handleBridgedTokensAndCall\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"}],\"name\":\"handleNativeTokens\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"},{\"internalType\":\"bytes\",\"name\":\"_data\",\"type\":\"bytes\"}],\"name\":\"handleNativeTokensAndCall\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"}]"},{"chain_id":10200,"address":"0x8448E15d0e706C0298dECA99F0b4744030e59d7d","version":6,"started_at_block":8199150,"kind":"amb_proxy","abi":"[{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"messageId\",\"type\":\"bytes32\"},{\"indexed\":false,\"name\":\"encodedData\",\"type\":\"bytes\"}],\"name\":\"UserRequestForSignature\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"sender\",\"type\":\"address\"},{\"indexed\":true,\"name\":\"executor\",\"type\":\"address\"},{\"indexed\":true,\"name\":\"messageId\",\"type\":\"bytes32\"},{\"indexed\":false,\"name\":\"status\",\"type\":\"bool\"}],\"name\":\"AffirmationCompleted\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"signer\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"messageHash\",\"type\":\"bytes32\"}],\"name\":\"SignedForUserRequest\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"signer\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"messageHash\",\"type\":\"bytes32\"}],\"name\":\"SignedForAffirmation\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"authorityResponsibleForRelay\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"messageHash\",\"type\":\"bytes32\"},{\"indexed\":false,\"name\":\"NumberOfCollectedSignatures\",\"type\":\"uint256\"}],\"name\":\"CollectedSignatures\",\"type\":\"event\"}]"},{"chain_id":10200,"address":"0x82f63B9730f419CbfEEF10d58a522203838d74c8","version":8,"started_at_block":8199827,"kind":"omnibridge_mediator","abi":"[{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"internalType\":\"bytes32\",\"name\":\"messageId\",\"type\":\"bytes32\"},{\"indexed\":false,\"internalType\":\"address\",\"name\":\"token\",\"type\":\"address\"},{\"indexed\":false,\"internalType\":\"address\",\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"internalType\":\"uint256\",\"name\":\"value\",\"type\":\"uint256\"}],\"name\":\"FailedMessageFixed\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"internalType\":\"address\",\"name\":\"nativeToken\",\"type\":\"address\"},{\"indexed\":true,\"internalType\":\"address\",\"name\":\"bridgedToken\",\"type\":\"address\"}],\"name\":\"NewTokenRegistered\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"internalType\":\"address\",\"name\":\"token\",\"type\":\"address\"},{\"indexed\":true,\"internalType\":\"address\",\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"internalType\":\"uint256\",\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":true,\"internalType\":\"bytes32\",\"name\":\"messageId\",\"type\":\"bytes32\"}],\"name\":\"TokensBridged\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"internalType\":\"address\",\"name\":\"token\",\"type\":\"address\"},{\"indexed\":true,\"internalType\":\"address\",\"name\":\"sender\",\"type\":\"address\"},{\"indexed\":false,\"internalType\":\"uint256\",\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":true,\"internalType\":\"bytes32\",\"name\":\"messageId\",\"type\":\"bytes32\"}],\"name\":\"TokensBridgingInitiated\",\"type\":\"event\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"string\",\"name\":\"_name\",\"type\":\"string\"},{\"internalType\":\"string\",\"name\":\"_symbol\",\"type\":\"string\"},{\"internalType\":\"uint8\",\"name\":\"_decimals\",\"type\":\"uint8\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"}],\"name\":\"deployAndHandleBridgedTokens\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"string\",\"name\":\"_name\",\"type\":\"string\"},{\"internalType\":\"string\",\"name\":\"_symbol\",\"type\":\"string\"},{\"internalType\":\"uint8\",\"name\":\"_decimals\",\"type\":\"uint8\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"},{\"internalType\":\"bytes\",\"name\":\"_data\",\"type\":\"bytes\"}],\"name\":\"deployAndHandleBridgedTokensAndCall\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"}],\"name\":\"handleBridgedTokens\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"},{\"internalType\":\"bytes\",\"name\":\"_data\",\"type\":\"bytes\"}],\"name\":\"handleBridgedTokensAndCall\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"}],\"name\":\"handleNativeTokens\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"},{\"inputs\":[{\"internalType\":\"address\",\"name\":\"_token\",\"type\":\"address\"},{\"internalType\":\"address\",\"name\":\"_recipient\",\"type\":\"address\"},{\"internalType\":\"uint256\",\"name\":\"_value\",\"type\":\"uint256\"},{\"internalType\":\"bytes\",\"name\":\"_data\",\"type\":\"bytes\"}],\"name\":\"handleNativeTokensAndCall\",\"outputs\":[],\"stateMutability\":\"nonpayable\",\"type\":\"function\"}]"}]}'
```

</details>

Field by field:

```bash
INTERCHAIN_INDEXER_BRIDGES__1001__NAME=AMB/Omnibridge
INTERCHAIN_INDEXER_BRIDGES__1001__TYPE=amb
INTERCHAIN_INDEXER_BRIDGES__1001__INDEXER_TYPE=amb
INTERCHAIN_INDEXER_BRIDGES__1001__ENABLED=true
INTERCHAIN_INDEXER_BRIDGES__1001__API_URL=null
INTERCHAIN_INDEXER_BRIDGES__1001__UI_URL=null
INTERCHAIN_INDEXER_BRIDGES__1001__DOCS_URL='https://docs.gnosischain.com/bridges/About%20Token%20Bridges/amb-bridge'
```

#### Contracts of bridge `1001`

```bash
# chain 11155111, version 6, amb_proxy
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__11155111__0xf2546d6648bd2af6a008a7e7c1542bb240329e11__6__STARTED_AT_BLOCK=5272294
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__11155111__0xf2546d6648bd2af6a008a7e7c1542bb240329e11__6__KIND=amb_proxy
```

```bash
# chain 11155111, version 6, omnibridge_mediator
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__11155111__0x63e47c5e3303dddcaf3b404b1ccf9eb633652e9e__6__STARTED_AT_BLOCK=5272539
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__11155111__0x63e47c5e3303dddcaf3b404b1ccf9eb633652e9e__6__KIND=omnibridge_mediator
```

```bash
# chain 10200, version 6, amb_proxy
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__10200__0x8448E15d0e706C0298dECA99F0b4744030e59d7d__6__STARTED_AT_BLOCK=8199150
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__10200__0x8448E15d0e706C0298dECA99F0b4744030e59d7d__6__KIND=amb_proxy
```

```bash
# chain 10200, version 8, omnibridge_mediator
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__10200__0x82f63B9730f419CbfEEF10d58a522203838d74c8__8__STARTED_AT_BLOCK=8199827
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__10200__0x82f63B9730f419CbfEEF10d58a522203838d74c8__8__KIND=omnibridge_mediator
```

<details>
<summary>ABIs — 4 variables, inline JSON</summary>

```bash
# chain 11155111, version 6, amb_proxy
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__11155111__0xf2546d6648bd2af6a008a7e7c1542bb240329e11__6__ABI='[{"anonymous":false,"inputs":[{"indexed":true,"name":"messageId","type":"bytes32"},{"indexed":false,"name":"encodedData","type":"bytes"}],"name":"UserRequestForAffirmation","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"name":"sender","type":"address"},{"indexed":true,"name":"executor","type":"address"},{"indexed":true,"name":"messageId","type":"bytes32"},{"indexed":false,"name":"status","type":"bool"}],"name":"RelayedMessage","type":"event"}]'
```

```bash
# chain 11155111, version 6, omnibridge_mediator
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__11155111__0x63e47c5e3303dddcaf3b404b1ccf9eb633652e9e__6__ABI='[{"anonymous":false,"inputs":[{"indexed":true,"internalType":"bytes32","name":"messageId","type":"bytes32"},{"indexed":false,"internalType":"address","name":"token","type":"address"},{"indexed":false,"internalType":"address","name":"recipient","type":"address"},{"indexed":false,"internalType":"uint256","name":"value","type":"uint256"}],"name":"FailedMessageFixed","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"internalType":"address","name":"nativeToken","type":"address"},{"indexed":true,"internalType":"address","name":"bridgedToken","type":"address"}],"name":"NewTokenRegistered","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"internalType":"address","name":"token","type":"address"},{"indexed":true,"internalType":"address","name":"recipient","type":"address"},{"indexed":false,"internalType":"uint256","name":"value","type":"uint256"},{"indexed":true,"internalType":"bytes32","name":"messageId","type":"bytes32"}],"name":"TokensBridged","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"internalType":"address","name":"token","type":"address"},{"indexed":true,"internalType":"address","name":"sender","type":"address"},{"indexed":false,"internalType":"uint256","name":"value","type":"uint256"},{"indexed":true,"internalType":"bytes32","name":"messageId","type":"bytes32"}],"name":"TokensBridgingInitiated","type":"event"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"string","name":"_name","type":"string"},{"internalType":"string","name":"_symbol","type":"string"},{"internalType":"uint8","name":"_decimals","type":"uint8"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"}],"name":"deployAndHandleBridgedTokens","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"string","name":"_name","type":"string"},{"internalType":"string","name":"_symbol","type":"string"},{"internalType":"uint8","name":"_decimals","type":"uint8"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"},{"internalType":"bytes","name":"_data","type":"bytes"}],"name":"deployAndHandleBridgedTokensAndCall","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"}],"name":"handleBridgedTokens","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"},{"internalType":"bytes","name":"_data","type":"bytes"}],"name":"handleBridgedTokensAndCall","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"}],"name":"handleNativeTokens","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"},{"internalType":"bytes","name":"_data","type":"bytes"}],"name":"handleNativeTokensAndCall","outputs":[],"stateMutability":"nonpayable","type":"function"}]'
```

```bash
# chain 10200, version 6, amb_proxy
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__10200__0x8448E15d0e706C0298dECA99F0b4744030e59d7d__6__ABI='[{"anonymous":false,"inputs":[{"indexed":true,"name":"messageId","type":"bytes32"},{"indexed":false,"name":"encodedData","type":"bytes"}],"name":"UserRequestForSignature","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"name":"sender","type":"address"},{"indexed":true,"name":"executor","type":"address"},{"indexed":true,"name":"messageId","type":"bytes32"},{"indexed":false,"name":"status","type":"bool"}],"name":"AffirmationCompleted","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"name":"signer","type":"address"},{"indexed":false,"name":"messageHash","type":"bytes32"}],"name":"SignedForUserRequest","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"name":"signer","type":"address"},{"indexed":false,"name":"messageHash","type":"bytes32"}],"name":"SignedForAffirmation","type":"event"},{"anonymous":false,"inputs":[{"indexed":false,"name":"authorityResponsibleForRelay","type":"address"},{"indexed":false,"name":"messageHash","type":"bytes32"},{"indexed":false,"name":"NumberOfCollectedSignatures","type":"uint256"}],"name":"CollectedSignatures","type":"event"}]'
```

```bash
# chain 10200, version 8, omnibridge_mediator
INTERCHAIN_INDEXER_BRIDGES__1001__CONTRACTS__10200__0x82f63B9730f419CbfEEF10d58a522203838d74c8__8__ABI='[{"anonymous":false,"inputs":[{"indexed":true,"internalType":"bytes32","name":"messageId","type":"bytes32"},{"indexed":false,"internalType":"address","name":"token","type":"address"},{"indexed":false,"internalType":"address","name":"recipient","type":"address"},{"indexed":false,"internalType":"uint256","name":"value","type":"uint256"}],"name":"FailedMessageFixed","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"internalType":"address","name":"nativeToken","type":"address"},{"indexed":true,"internalType":"address","name":"bridgedToken","type":"address"}],"name":"NewTokenRegistered","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"internalType":"address","name":"token","type":"address"},{"indexed":true,"internalType":"address","name":"recipient","type":"address"},{"indexed":false,"internalType":"uint256","name":"value","type":"uint256"},{"indexed":true,"internalType":"bytes32","name":"messageId","type":"bytes32"}],"name":"TokensBridged","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"internalType":"address","name":"token","type":"address"},{"indexed":true,"internalType":"address","name":"sender","type":"address"},{"indexed":false,"internalType":"uint256","name":"value","type":"uint256"},{"indexed":true,"internalType":"bytes32","name":"messageId","type":"bytes32"}],"name":"TokensBridgingInitiated","type":"event"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"string","name":"_name","type":"string"},{"internalType":"string","name":"_symbol","type":"string"},{"internalType":"uint8","name":"_decimals","type":"uint8"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"}],"name":"deployAndHandleBridgedTokens","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"string","name":"_name","type":"string"},{"internalType":"string","name":"_symbol","type":"string"},{"internalType":"uint8","name":"_decimals","type":"uint8"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"},{"internalType":"bytes","name":"_data","type":"bytes"}],"name":"deployAndHandleBridgedTokensAndCall","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"}],"name":"handleBridgedTokens","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"},{"internalType":"bytes","name":"_data","type":"bytes"}],"name":"handleBridgedTokensAndCall","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"}],"name":"handleNativeTokens","outputs":[],"stateMutability":"nonpayable","type":"function"},{"inputs":[{"internalType":"address","name":"_token","type":"address"},{"internalType":"address","name":"_recipient","type":"address"},{"internalType":"uint256","name":"_value","type":"uint256"},{"internalType":"bytes","name":"_data","type":"bytes"}],"name":"handleNativeTokensAndCall","outputs":[],"stateMutability":"nonpayable","type":"function"}]'
```

</details>

### Bridge `1003` — xDai Bridge (testnet)

The classic xDai bridge (`ForeignBridgeErcToNative` / `HomeBridgeErcToNative`) between Sepolia and Chiado — ERC-20 locked on Sepolia, native xDAI minted on Chiado. Two proxy addresses, three configured version windows: one Foreign, two Home (both on the same Chiado proxy address, `0xccA0Dc2A058884e62082312F09541cC7566406f0`).

`version` is the proxy's own `EternalStorageProxy.version()` counter, read from the chain: Sepolia reports `2`, Chiado reports `2` then `3`. Those numbers are **not** the mainnet bridge's `9`/`10` and `6`/`7` — the counter restarts per deployment, and `indexer/xdai/version.rs` keys its grammar table on `(chain_id, side, version)` for exactly that reason. Writing a mainnet version number here, or these numbers under a mainnet chain id, is a hard startup error rather than a silent mis-selection.

`started_at_block` is an **epoch floor**, not just a scan start, and neither value is adjustable without re-reading the research note:

- Sepolia `8239484` is the Foreign v1→v2 upgrade, where `UserRequestForAffirmation` gained its `bytes32` nonce. Below it the event is the two-argument form with no identity field at all.
- Chiado `15562365` is the first block whose Home source-event (`UserRequestForSignature`) carries a nonce — the identity epoch floor for **both** registered Chiado Home windows, `ChiadoHomeV2` (three-argument `UserRequestForSignature`, this window) and `ChiadoHomeV3` (four-argument, `started_at_block=20553827`). `20553827` is a **grammar** boundary only — the block where the Home source-event gained its `token` argument — not a second identity epoch.

Earlier revisions of this document lowered the floor no further than `20553827` and accepted that Sepolia nonces 0, 1 and 2 would stay permanently `Initiated`, on the theory that hash-keyed `AffirmationCompleted`/`RelayedMessage` completions below that block could not be resolved to their canonical nonce identity. That is no longer the constraint: a hash-keyed completion whose source receipt carries a modern source event now resolves to that event's nonce as its canonical identity (the raw hash becomes observation provenance only), so the floor only needs to sit at or below the earliest nonce-keyed completion in the window (block `15612527`, nonce `0`) — which `15562365` satisfies. Multiple destination executions that resolve to one canonical identity (Sepolia nonces 0, 1 and 3 each have two) are handled as multiple-execution anomalies (`amb_message_anomalies` + `protocol_metadata.multiple_executions`), not by narrowing the scan window.

See `.memory-bank/research/xdai-bridge-testnet-deployment-fit.md` and `.memory-bank/research/xdai-bridge-sepolia-chiado-upgrade-history.md` for the on-chain evidence behind both blocks and the per-affirmation breakdown.

One variable — all 3 contracts included, since `contracts` is replaced wholesale:

<details>
<summary><code>INTERCHAIN_INDEXER_BRIDGES__1003</code> — ABIs included</summary>

```bash
INTERCHAIN_INDEXER_BRIDGES__1003='{"name":"xDai Bridge (testnet)","type":"xdai","indexer_type":"xdai","enabled":true,"api_url":null,"ui_url":null,"docs_url":"https://docs.gnosischain.com/bridges/About%20Token%20Bridges/xdai-bridge","contracts":[{"chain_id":11155111,"address":"0x180Ff98e734415Ecd35faC3d32940e1B45FaD0A2","version":2,"started_at_block":8239484,"kind":null,"abi":"[{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":false,\"name\":\"nonce\",\"type\":\"bytes32\"}],\"name\":\"UserRequestForAffirmation\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":false,\"name\":\"transactionHash\",\"type\":\"bytes32\"}],\"name\":\"RelayedMessage\",\"type\":\"event\"}]"},{"chain_id":10200,"address":"0xccA0Dc2A058884e62082312F09541cC7566406f0","version":2,"started_at_block":15562365,"kind":null,"abi":"[{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":false,\"name\":\"nonce\",\"type\":\"bytes32\"}],\"name\":\"UserRequestForSignature\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":false,\"name\":\"nonce\",\"type\":\"bytes32\"}],\"name\":\"AffirmationCompleted\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"signer\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"nonce\",\"type\":\"bytes32\"}],\"name\":\"SignedForAffirmation\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"signer\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"messageHash\",\"type\":\"bytes32\"}],\"name\":\"SignedForUserRequest\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"authorityResponsibleForRelay\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"messageHash\",\"type\":\"bytes32\"},{\"indexed\":false,\"name\":\"NumberOfCollectedSignatures\",\"type\":\"uint256\"}],\"name\":\"CollectedSignatures\",\"type\":\"event\"}]"},{"chain_id":10200,"address":"0xccA0Dc2A058884e62082312F09541cC7566406f0","version":3,"started_at_block":20553827,"kind":null,"abi":"[{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":false,\"name\":\"nonce\",\"type\":\"bytes32\"},{\"indexed\":false,\"name\":\"token\",\"type\":\"address\"}],\"name\":\"UserRequestForSignature\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"recipient\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"value\",\"type\":\"uint256\"},{\"indexed\":false,\"name\":\"nonce\",\"type\":\"bytes32\"}],\"name\":\"AffirmationCompleted\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"signer\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"nonce\",\"type\":\"bytes32\"}],\"name\":\"SignedForAffirmation\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":true,\"name\":\"signer\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"messageHash\",\"type\":\"bytes32\"}],\"name\":\"SignedForUserRequest\",\"type\":\"event\"},{\"anonymous\":false,\"inputs\":[{\"indexed\":false,\"name\":\"authorityResponsibleForRelay\",\"type\":\"address\"},{\"indexed\":false,\"name\":\"messageHash\",\"type\":\"bytes32\"},{\"indexed\":false,\"name\":\"NumberOfCollectedSignatures\",\"type\":\"uint256\"}],\"name\":\"CollectedSignatures\",\"type\":\"event\"}]"}]}'
```

</details>

Field by field:

```bash
INTERCHAIN_INDEXER_BRIDGES__1003__NAME='xDai Bridge (testnet)'
INTERCHAIN_INDEXER_BRIDGES__1003__TYPE=xdai
INTERCHAIN_INDEXER_BRIDGES__1003__INDEXER_TYPE=xdai
INTERCHAIN_INDEXER_BRIDGES__1003__ENABLED=true
INTERCHAIN_INDEXER_BRIDGES__1003__API_URL=null
INTERCHAIN_INDEXER_BRIDGES__1003__UI_URL=null
INTERCHAIN_INDEXER_BRIDGES__1003__DOCS_URL='https://docs.gnosischain.com/bridges/About%20Token%20Bridges/xdai-bridge'
```

#### Contracts of bridge `1003`

```bash
# chain 11155111, version 2 — Sepolia Foreign proxy
INTERCHAIN_INDEXER_BRIDGES__1003__CONTRACTS__11155111__0x180Ff98e734415Ecd35faC3d32940e1B45FaD0A2__2__STARTED_AT_BLOCK=8239484
```

```bash
# chain 10200, version 2 — Chiado Home proxy, three-argument UserRequestForSignature window
INTERCHAIN_INDEXER_BRIDGES__1003__CONTRACTS__10200__0xccA0Dc2A058884e62082312F09541cC7566406f0__2__STARTED_AT_BLOCK=15562365
```

```bash
# chain 10200, version 3 — Chiado Home proxy, four-argument UserRequestForSignature window
INTERCHAIN_INDEXER_BRIDGES__1003__CONTRACTS__10200__0xccA0Dc2A058884e62082312F09541cC7566406f0__3__STARTED_AT_BLOCK=20553827
```

<details>
<summary>ABIs — 3 variables, inline JSON</summary>

All three are the mainnet xDai ABIs verbatim (`config/xdai/bridges.json`): every `topic0` was verified identical on the testnet proxies, and `assert_canonical_topics` rejects anything else. The two Chiado windows share every event except `UserRequestForSignature`'s argument count (three vs. four — `token` was added in v3).

```bash
# chain 11155111, version 2 — Sepolia Foreign proxy
INTERCHAIN_INDEXER_BRIDGES__1003__CONTRACTS__11155111__0x180Ff98e734415Ecd35faC3d32940e1B45FaD0A2__2__ABI='[{"anonymous":false,"inputs":[{"indexed":false,"name":"recipient","type":"address"},{"indexed":false,"name":"value","type":"uint256"},{"indexed":false,"name":"nonce","type":"bytes32"}],"name":"UserRequestForAffirmation","type":"event"},{"anonymous":false,"inputs":[{"indexed":false,"name":"recipient","type":"address"},{"indexed":false,"name":"value","type":"uint256"},{"indexed":false,"name":"transactionHash","type":"bytes32"}],"name":"RelayedMessage","type":"event"}]'
```

```bash
# chain 10200, version 2 — Chiado Home proxy, three-argument UserRequestForSignature window
INTERCHAIN_INDEXER_BRIDGES__1003__CONTRACTS__10200__0xccA0Dc2A058884e62082312F09541cC7566406f0__2__ABI='[{"anonymous":false,"inputs":[{"indexed":false,"name":"recipient","type":"address"},{"indexed":false,"name":"value","type":"uint256"},{"indexed":false,"name":"nonce","type":"bytes32"}],"name":"UserRequestForSignature","type":"event"},{"anonymous":false,"inputs":[{"indexed":false,"name":"recipient","type":"address"},{"indexed":false,"name":"value","type":"uint256"},{"indexed":false,"name":"nonce","type":"bytes32"}],"name":"AffirmationCompleted","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"name":"signer","type":"address"},{"indexed":false,"name":"nonce","type":"bytes32"}],"name":"SignedForAffirmation","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"name":"signer","type":"address"},{"indexed":false,"name":"messageHash","type":"bytes32"}],"name":"SignedForUserRequest","type":"event"},{"anonymous":false,"inputs":[{"indexed":false,"name":"authorityResponsibleForRelay","type":"address"},{"indexed":false,"name":"messageHash","type":"bytes32"},{"indexed":false,"name":"NumberOfCollectedSignatures","type":"uint256"}],"name":"CollectedSignatures","type":"event"}]'
```

```bash
# chain 10200, version 3 — Chiado Home proxy, four-argument UserRequestForSignature window
INTERCHAIN_INDEXER_BRIDGES__1003__CONTRACTS__10200__0xccA0Dc2A058884e62082312F09541cC7566406f0__3__ABI='[{"anonymous":false,"inputs":[{"indexed":false,"name":"recipient","type":"address"},{"indexed":false,"name":"value","type":"uint256"},{"indexed":false,"name":"nonce","type":"bytes32"},{"indexed":false,"name":"token","type":"address"}],"name":"UserRequestForSignature","type":"event"},{"anonymous":false,"inputs":[{"indexed":false,"name":"recipient","type":"address"},{"indexed":false,"name":"value","type":"uint256"},{"indexed":false,"name":"nonce","type":"bytes32"}],"name":"AffirmationCompleted","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"name":"signer","type":"address"},{"indexed":false,"name":"nonce","type":"bytes32"}],"name":"SignedForAffirmation","type":"event"},{"anonymous":false,"inputs":[{"indexed":true,"name":"signer","type":"address"},{"indexed":false,"name":"messageHash","type":"bytes32"}],"name":"SignedForUserRequest","type":"event"},{"anonymous":false,"inputs":[{"indexed":false,"name":"authorityResponsibleForRelay","type":"address"},{"indexed":false,"name":"messageHash","type":"bytes32"},{"indexed":false,"name":"NumberOfCollectedSignatures","type":"uint256"}],"name":"CollectedSignatures","type":"event"}]'
```

</details>

### Bridge `1004` — OP Interop (OP Sepolia/Unichain Sepolia)

OP Stack native interop between OP Sepolia and Unichain Sepolia, read from the
`0x42…` predeploys; the events are pinned in code, so there is no `ABI`
variable. `version` is this service's grammar revision, not an on-chain
counter. `started_at_block` is each chain's Lagoon activation block. Kinds,
addresses and the evidence for both blocks:
[`config/op-interop/ENVs.md`](../op-interop/ENVs.md#testnet-set).

`contracts` is replaced wholesale by the single-variable form, so a per-field
override is the safer pinpoint change once the bridge already exists — use
the field-by-field contract blocks below rather than re-supplying the whole
bridge as JSON.

```bash
INTERCHAIN_INDEXER_BRIDGES__1004__NAME='OP Interop (OP Sepolia/Unichain Sepolia)'
INTERCHAIN_INDEXER_BRIDGES__1004__TYPE=op_interop
INTERCHAIN_INDEXER_BRIDGES__1004__INDEXER_TYPE=op_interop
INTERCHAIN_INDEXER_BRIDGES__1004__ENABLED=true
INTERCHAIN_INDEXER_BRIDGES__1004__API_URL=null
INTERCHAIN_INDEXER_BRIDGES__1004__UI_URL=null
INTERCHAIN_INDEXER_BRIDGES__1004__DOCS_URL='https://specs.optimism.io/interop/messaging.html'
```

#### Contracts of bridge `1004`

```bash
# chain 11155420 (OP Sepolia), CrossL2Inbox
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__11155420__0x4200000000000000000000000000000000000022__1__STARTED_AT_BLOCK=52557931
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__11155420__0x4200000000000000000000000000000000000022__1__KIND=cross_l2_inbox
```

```bash
# chain 11155420 (OP Sepolia), L2ToL2CrossDomainMessenger
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__11155420__0x4200000000000000000000000000000000000023__1__STARTED_AT_BLOCK=52557931
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__11155420__0x4200000000000000000000000000000000000023__1__KIND=l2_to_l2_messenger
```

```bash
# chain 11155420 (OP Sepolia), SuperchainETHBridge
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__11155420__0x4200000000000000000000000000000000000024__1__STARTED_AT_BLOCK=52557931
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__11155420__0x4200000000000000000000000000000000000024__1__KIND=superchain_eth_bridge
```

```bash
# chain 11155420 (OP Sepolia), UndeliveredMessageExporter
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__11155420__0x4200000000000000000000000000000000000030__1__STARTED_AT_BLOCK=52557931
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__11155420__0x4200000000000000000000000000000000000030__1__KIND=undelivered_message_exporter
```

```bash
# chain 1301 (Unichain Sepolia), CrossL2Inbox
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__1301__0x4200000000000000000000000000000000000022__1__STARTED_AT_BLOCK=70065973
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__1301__0x4200000000000000000000000000000000000022__1__KIND=cross_l2_inbox
```

```bash
# chain 1301 (Unichain Sepolia), L2ToL2CrossDomainMessenger
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__1301__0x4200000000000000000000000000000000000023__1__STARTED_AT_BLOCK=70065973
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__1301__0x4200000000000000000000000000000000000023__1__KIND=l2_to_l2_messenger
```

```bash
# chain 1301 (Unichain Sepolia), SuperchainETHBridge
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__1301__0x4200000000000000000000000000000000000024__1__STARTED_AT_BLOCK=70065973
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__1301__0x4200000000000000000000000000000000000024__1__KIND=superchain_eth_bridge
```

```bash
# chain 1301 (Unichain Sepolia), UndeliveredMessageExporter
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__1301__0x4200000000000000000000000000000000000030__1__STARTED_AT_BLOCK=70065973
INTERCHAIN_INDEXER_BRIDGES__1004__CONTRACTS__1301__0x4200000000000000000000000000000000000030__1__KIND=undelivered_message_exporter
```

## Clusters

Read API presets served under `/api/v1/clusters/<id>/…`. Field reference and
startup checks: [`config/ENVs.md`](../ENVs.md#clusters). No cluster below sets
`include_unindexed_chains`, so all use its default, `false`.

### Cluster `sepolia`

One variable:

```bash
INTERCHAIN_INDEXER_CLUSTERS__SEPOLIA='{"home_chain_id":11155111}'
```

Field by field:

```bash
INTERCHAIN_INDEXER_CLUSTERS__SEPOLIA__HOME_CHAIN_ID=11155111
```

### Cluster `chiado`

One variable:

```bash
INTERCHAIN_INDEXER_CLUSTERS__CHIADO='{"home_chain_id":10200,"bridge_ids":[1001,1003]}'
```

Field by field:

```bash
INTERCHAIN_INDEXER_CLUSTERS__CHIADO__HOME_CHAIN_ID=10200
INTERCHAIN_INDEXER_CLUSTERS__CHIADO__BRIDGE_IDS='[1001,1003]'
```

### Clusters `op-sepolia` and `unichain-sepolia`

One cluster per OP interop chain, each limited to bridge `1004`, the only
bridge that indexes it. The ids contain `-`, which a shell cannot export in a
variable name, so the entry and field forms (`…__OP-SEPOLIA`,
`…__UNICHAIN-SEPOLIA__HOME_CHAIN_ID`) work only where the environment is set
without a shell, such as Kubernetes. From a shell use the whole-array form,
which patches both entries at once:

```bash
INTERCHAIN_INDEXER_CLUSTERS='[{"id":"op-sepolia","home_chain_id":11155420,"bridge_ids":[1004]},{"id":"unichain-sepolia","home_chain_id":1301,"bridge_ids":[1004]}]'
```

One variable per cluster (no shell):

```bash
INTERCHAIN_INDEXER_CLUSTERS__OP-SEPOLIA='{"home_chain_id":11155420,"bridge_ids":[1004]}'
INTERCHAIN_INDEXER_CLUSTERS__UNICHAIN-SEPOLIA='{"home_chain_id":1301,"bridge_ids":[1004]}'
```

The `sepolia` cluster sets no `bridge_ids`, so its bridge and chain
directories also list bridge `1004`, OP Sepolia and Unichain Sepolia, although
no message of that bridge touches Sepolia (its message lists stay filtered by
`home_chain_id`). The `ethereum` cluster of `config/full-mainnet` lists
Avalanche ICTT the same way.

### Cluster `multichain`

No filters: every chain and every bridge, with unindexed chains hidden, the
same as a legacy route called without filter params. The one exception is
message details: the cluster route also hides a message its own bridge could not
fully observe (404), while the legacy details route returns it. An empty
cluster has no fields, so there is only the entry form:

```bash
INTERCHAIN_INDEXER_CLUSTERS__MULTICHAIN='{}'
```
