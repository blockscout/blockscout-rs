// SPDX-License-Identifier: LicenseRef-Blockscout

#![allow(clippy::derive_partial_eq_without_eq)]

mod sorted_struct;

pub mod blockscout {
    pub mod interchain_indexer {
        pub mod v1 {
            include!(concat!(
                env!("OUT_DIR"),
                "/blockscout.interchain_indexer.v1.rs"
            ));
        }
    }
}
