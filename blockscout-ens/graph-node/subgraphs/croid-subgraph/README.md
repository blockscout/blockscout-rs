# Cronos ID Subgraph

Indexes [Cronos ID](https://docs.cronosid.xyz) (`.cro`) on Cronos mainnet (chain 25).

Cronos ID is an ENS v1 fork, so this is a copy of [ens-subgraph](../ens-subgraph)
with the `.cro` base node and without the NameWrapper and the pre-migration registry.

- The registry, registrar and controller ABIs are Cronos ID's verified ones from
  [explorer.cronos.org](https://explorer.cronos.org). Their events have the same
  signatures and parameter names as ENS's, so the handlers are ENS's.
- `abis/PublicResolver.json` is ENS's. The `Resolver` data source has no address
  and picks up events from any resolver on the chain, not only Cronos ID's
  `PublicResolver` (`0xDe2d3458424683B0a29d056db819a2A6b99C5bfD`). That one is the
  pre-2023 ENS resolver, without `VersionChanged`, `AuthorisationChanged` or the
  4-argument `TextChanged`.
- `LaunchRegistrarController` (`0xAfF2b5CF1950E8Fb22907CcD643728a5Dc75278B`) is the
  controller used at launch, which the Cronos ID docs no longer list. Without it,
  names registered in the first months have no label.
- All three controllers register through `CRORegistrar.registerExtra`, which ENS
  doesn't have. It emits `NameRegistered` before it creates the name's node in the
  registry (`setSubnodeRecord`), the reverse of ENS's `register`.
  `handleNameRegistered` therefore creates the `Domain` itself instead of skipping
  the registration.

Deploy it as `croid-subgraph` with the graph-node deployer
(`just deploy-subgraph croid` from `blockscout-ens`) or with this directory's
`justfile`.
