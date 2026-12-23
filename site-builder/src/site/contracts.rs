// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Walrus Sites contract bindings. Provides an interface for looking up contract function, modules,
//! and type names.

pub use walrus_sdk::sui::contracts::{
    AssociatedContractStruct,
    FunctionTag,
    StructTag,
    TypeOriginMap,
};
pub use walrus_sui::contract_ident;

pub mod site {
    walrus_sui::contract_ident!(struct site::Site);
    walrus_sui::contract_ident!(fn site::new_site);
    walrus_sui::contract_ident!(fn site::burn);
    walrus_sui::contract_ident!(fn site::update_metadata);
    walrus_sui::contract_ident!(fn site::update_name);
    // Resource functions
    walrus_sui::contract_ident!(struct site::Resource);
    walrus_sui::contract_ident!(struct site::ResourcePath);
    walrus_sui::contract_ident!(fn site::remove_resource_if_exists);
    walrus_sui::contract_ident!(fn site::new_resource);
    walrus_sui::contract_ident!(fn site::add_resource);
    walrus_sui::contract_ident!(fn site::add_header);
    // Routes functions
    walrus_sui::contract_ident!(struct site::Routes);
    walrus_sui::contract_ident!(fn site::create_routes);
    walrus_sui::contract_ident!(fn site::insert_route);
    walrus_sui::contract_ident!(fn site::remove_all_routes_if_exist);
    // Redirect functions
    walrus_sui::contract_ident!(fn site::create_redirects);
    walrus_sui::contract_ident!(fn site::set_redirects);
    walrus_sui::contract_ident!(fn site::take_redirects_if_exist);
    walrus_sui::contract_ident!(fn site::insert_redirect);
    // Range functions
    walrus_sui::contract_ident!(fn site::new_range_option);
}

pub mod redirects {
    walrus_sui::contract_ident!(struct redirects::Redirects);
    walrus_sui::contract_ident!(fn redirects::empty);
}

pub mod walrus {
    walrus_sui::contract_ident!(struct blob::Blob);
    walrus_sui::contract_ident!(fn system::extend_blob);
}

pub mod dynamic_field {
    walrus_sui::contract_ident!(struct dynamic_field::Field);
}

pub mod suins {
    walrus_sui::contract_ident!(struct name_record::NameRecord);
    walrus_sui::contract_ident!(struct domain::Domain);
}

pub mod staking {
    walrus_sui::contract_ident!(struct staking::Staking);
}

pub mod staking_inner {
    walrus_sui::contract_ident!(struct staking_inner::StakingInnerV1);
}
