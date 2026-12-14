# Arb Name Service Subgraph

Indexes SPACE ID `.arb` names on Arbitrum One.

## Start block and controllers

All data sources start at block `56550417`, where `.arb` was created in the registry.
Registrations began a few thousand blocks later, before the public launch in March 2023,
so a later start block drops names and leaves BENS with incomplete domains.

The registrar has had many controllers. They all emit the same
`NameRegistered(string,…)` / `NameRenewed(string,…)` events, which are the only source of
the plain-text label. Each one is a separate data source with the same handlers, starting
at the block where the registrar added it (`ControllerAdded`):

| Data source                   | Address                                      | Controller during blocks       |
|-------------------------------|----------------------------------------------|--------------------------------|
| `LegacyRegistrarController1`  | `0x9076563E92766160742c2a5490C6209E40858D3a` | 56554142–60181697, 64940195–64956246 |
| `LegacyRegistrarController2`  | `0x37E2831E11Ad731882e181F5e9A9a2B58BDaDb2a` | 62752868–64457966              |
| `LegacyRegistrarController3`  | `0x2eD07e2D88AC4a35c8F04E469566a3314d889eF2` | 65027486–67565396              |
| `LegacyRegistrarController4`  | `0xa51FE2CaC39b1AAee8c0C261dDd05cc996d2ea1B` | 67293598–74821239              |
| `LegacyRegistrarController5`  | `0xB7dA95Ec908Cba7587b2243CA45D5A2Fa92cE618` | 71095078–74820887              |
| `LegacyRegistrarController6`  | `0x3f20e8A2b6990C1712717f5Dea8C532952bE6c90` | 74528416–96670917              |
| `LegacyRegistrarController7`  | `0x816592127416b55F8D1E98F1c569f60c59bf907f` | 96283465–183248043             |
| `LegacyRegistrarController8`  | `0x7dc5101111a607c49C5D2bA6C36D5b331B5D1C7D` | 124420182–132167979            |
| `LegacyRegistrarController9`  | `0x36bDa80739B6cF725a324454fB060Fe963348d2B` | 146605358–178292422            |
| `LegacyRegistrarController10` | `0x6f4b79a1618498F0F273dDE939be1DD16Ea7b4f5` | 178290936–178630721            |
| `RegistrarController`         | `0xf2198DfDCEcfb67e6028Ac64D0890f2A99bB6975` | 178630721–now                  |

`0x8cdE004212f804E20c23eb608a57De2533e927D7` has also been a controller since block
242032730, but it has never emitted either event, so it isn't indexed.

If the registrar gets a new controller, add it here and in `subgraph.yaml` / `networks.json`.
To list them, query the registrar's `ControllerAdded` / `ControllerRemoved` logs.

## Deployment

Production runs this subgraph as `arb-subgraph-v2` (see `../../deployer/config.json`).
BENS picks the newest deployment of a subgraph name on startup, synced or not, so a
manifest change that needs a resync should go out under a new subgraph name, and BENS
should be switched to it only after it has caught up with the chain head.
