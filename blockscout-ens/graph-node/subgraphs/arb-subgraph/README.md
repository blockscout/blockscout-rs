# Arb Name Service Subgraph

Indexes SPACE ID `.arb` names on Arbitrum One.

## Start block and controllers

All data sources start at block `56550417`, where `.arb` was created in the registry.
Registrations began a few thousand blocks later, before the public launch in March 2023,
so a later start block drops names and leaves BENS with incomplete domains.

The registrar has had several controllers. They all emit the same
`NameRegistered(string,…)` / `NameRenewed(string,…)` events, which are the only source of
the plain-text label. Each one is a separate data source with the same handlers:

| Data source                  | Address                                      | Added at block |
|------------------------------|----------------------------------------------|----------------|
| `LegacyRegistrarController1` | `0x9076563E92766160742c2a5490C6209E40858D3a` | 56554142       |
| `LegacyRegistrarController2` | `0x37E2831E11Ad731882e181F5e9A9a2B58BDaDb2a` | 62752868       |
| `LegacyRegistrarController3` | `0x2eD07e2D88AC4a35c8F04E469566a3314d889eF2` | 65027486       |
| `LegacyRegistrarController4` | `0xa51FE2CaC39b1AAee8c0C261dDd05cc996d2ea1B` | 67293598       |
| `LegacyRegistrarController5` | `0xB7dA95Ec908Cba7587b2243CA45D5A2Fa92cE618` | 71095078       |
| `RegistrarController`        | `0xf2198DfDCEcfb67e6028Ac64D0890f2A99bB6975` | current        |

If the registrar gets a new controller, add it here and in `subgraph.yaml` / `networks.json`.

## Deployment

Production runs this subgraph as `arb-subgraph-v2` (see `../../deployer/config.json`).
BENS picks the newest deployment of a subgraph name on startup, synced or not, so a
manifest change that needs a resync should go out under a new subgraph name, and BENS
should be switched to it only after it has caught up with the chain head.
