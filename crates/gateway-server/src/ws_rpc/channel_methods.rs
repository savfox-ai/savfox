//! Channel method registration. The same declaration generates the scope
//! lookup, boxed dispatch and JSON-RPC examples used by the contract tests.
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value;

use super::handlers::channel::*;
use super::handlers::channel_management::*;
use super::types::RpcResult;
use crate::auth::Scope;
use crate::session::SessionStore;
use crate::session_bridge::GatewayChannel;

macro_rules! channel_methods {
    (($params:ident, $channel:ident, $store:ident)
     $( $name:literal $scope:ident $handler:ident($($arg:ident),*) $request:tt => $result:tt; )+) => {
        #[deny(unreachable_patterns)]
        pub(crate) fn scope(name: &str) -> Option<Scope> {
            match name.strip_prefix("channels.")? {
                $($name => Some(Scope::$scope),)+
                _ => None,
            }
        }

        pub(super) fn dispatch<'a>(
            name: &str,
            $params: &'a Value,
            $channel: &'a Arc<GatewayChannel>,
            $store: &'a Arc<SessionStore>,
        ) -> Option<BoxFuture<'a, RpcResult>> {
            match name.strip_prefix("channels.")? {
                $($name => Some(Box::pin($handler($($arg),*))),)+
                _ => None,
            }
        }

        #[cfg(test)]
        fn examples() -> Vec<(Value, Scope, Value)> {
            use serde_json::json;
            vec![$((
                json!({"jsonrpc":"2.0","id":1,"method":concat!("channels.",$name),"params":$request}),
                Scope::$scope,
                json!({"jsonrpc":"2.0","id":1,"result":$result}),
            )),+]
        }
    };
}

channel_methods! {
    (params, channel, store)
    "list" Write handle_channels_list(channel)
        {} => {"channels":[]};
    "status" Write handle_channels_status(params, channel)
        {"probe":false} => {"channels":{},"instances":{}};
    "login" Write handle_channels_login(params, channel, store)
        {"platform":"matrix","id":"matrix-main"} => {"platform":"matrix","status":"started"};
    "logout" Write handle_channels_logout(params, channel)
        {"platform":"matrix","id":"matrix-main"} => {"platform":"matrix","status":"stopped"};
    "test" Write handle_channels_test(params, channel)
        {"platform":"matrix","id":"matrix-main"} => {"platform":"matrix","ok":true};
    "arkret.inspect" Write handle_channels_arkret_inspect(params, channel)
        {"id":"arkret-main"} => {"platform":"arkret","instance_id":"arkret-main"};
    "arkret.runtime_enrollment" Write handle_channels_arkret_runtime_enrollment(params, channel)
        {"config":{},"account_id":"main"} => {"ok":true,"agent_runtime_key_claim":{}};
    "arkret.verify_runtime_self" Write handle_channels_arkret_verify_runtime_self(params, channel)
        {"config":{},"account_id":"main"} => {"ok":true,"ready":false};
    "arkret.generate_runtime_key_ref" Write handle_channels_arkret_generate_runtime_key_ref(params, channel)
        {"account_id":"main"} => {"ok":true,"key_ref":{}};
    "arkret.unbind" Write handle_channels_arkret_unbind(params, channel)
        {"channel":"arkret-main"} => {"ok":true,"unbound":false};
    "matrix.invites" Write handle_channels_matrix_invites(params, channel)
        {"config_id":"matrix-main"} => {"invites":[]};
    "matrix.invite.accept" Write handle_channels_matrix_invite_accept(params, channel)
        {"config_id":"matrix-main","room_id":"!a:example.org"} => {"status":"accepted"};
    "matrix.invite.reject" Write handle_channels_matrix_invite_reject(params, channel)
        {"config_id":"matrix-main","room_id":"!a:example.org"} => {"status":"rejected"};
    "matrix.invite.dismiss" Write handle_channels_matrix_invite_dismiss(params, channel)
        {"config_id":"matrix-main","room_id":"!a:example.org"} => {"status":"dismissed"};
    "account.update" Write handle_channels_account_update(params, channel)
        {"platform":"matrix","account":"main","enabled":true} => {"status":"updated"};
    "nostr.profile.get" Admin handle_channels_nostr_profile_get(channel)
        {} => {"profile":{}};
    "nostr.profile.set" Admin handle_channels_nostr_profile_set(params, channel)
        {"profile":{}} => {"status":"saved","profile":{}};
    "nostr.profile.import" Admin handle_channels_nostr_profile_import(params, channel)
        {"public_key":"example"} => {"status":"imported","profile":{}};
    "nostr.profile.export" Admin handle_channels_nostr_profile_export(channel)
        {} => {"status":"exported","profile":{}};
    "nostr.relays.get" Write handle_channels_nostr_relays_get(channel)
        {} => {"relays":[]};
    "nostr.relays.set" Write handle_channels_nostr_relays_set(params, channel)
        {"relays":[]} => {"status":"saved","relays":[]};
    "config.list" Admin handle_channels_config_list(channel)
        {} => [];
    "config.get" Admin handle_channels_config_get(params, channel)
        {"channel":"matrix-main"} => {"config":null};
    "config.save" Admin handle_channels_config_save(params, channel, store)
        {"channel":"matrix","id":"matrix-main","config":{"enabled":false}} => {"status":"saved","config":{}};
    "config.delete" Admin handle_channels_config_delete(params, channel)
        {"channel":"matrix-main"} => {"deleted":false,"stopped":0};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_contracts_pass_through_gateway_scope_and_wire_types() {
        for (request, expected, response) in examples() {
            let request: crate::ws_rpc::types::JsonRpcRequest =
                serde_json::from_value(request).unwrap();
            assert_eq!(
                crate::auth::required_scope(&request.method),
                expected,
                "{}",
                request.method
            );
            assert_eq!(request.id, response["id"]);
            if request.method == "channels.status" {
                serde_json::from_value::<savfox_gateway_shared::ChannelsStatusSnapshot>(
                    response["result"].clone(),
                )
                .unwrap();
            }
        }
        assert!(scope("channels.unknown").is_none());
    }
}
