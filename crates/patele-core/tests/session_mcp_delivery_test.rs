//! `ToolSurfaceMode` as an EXECUTABLE delivery contract, driven off
//! `AGENT_PROBE_SPECS`.
//!
//! Before this test the mode was documentation: it said "patele writes no
//! global config for a bridge agent" but said nothing about what a **managed
//! spawn** must hand the session. Pi shipped with its endpoint inherited from
//! the parent process instead of resolved, which no per-agent test noticed —
//! the delivery contract had no home.
//!
//! So the table below is the home: every agent in `AGENT_PROBE_SPECS` must
//! declare which dialect carries its session MCP endpoint, and that dialect is
//! asserted to actually carry a non-empty URL + the session principal. An agent
//! added to the registry without a declared dialect fails this test — which is
//! the point (it caught `agy` on the way in).

use patele_core::host_registry::{ToolSurfaceMode, AGENT_PROBE_SPECS};
use patele_harness::execution::mcp_config::{
    project_bridge_child_env, SessionMcpEndpoint, BRIDGE_MCP_BEARER_ENV, BRIDGE_MCP_URL_ENV,
};

const URL: &str = "http://127.0.0.1:9100/mcp";
const SID: &str = "s77";
const SECRET: &str = "sekret";
const BEARER: &str = "patele-sid:s77:sekret";

/// The dialect a managed session's endpoint is projected into. Pi is a bridge
/// agent: the child env the patele bridge extension reads on load IS the
/// endpoint — there is no global config file to write and no native MCP config
/// surface to merge into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    BridgeChildEnv,
}

/// Which dialect each agent's adapter actually uses. Keep in sync with the
/// adapter — an unlisted agent is a hard failure, not a silent skip.
fn dialect_of(agent: &str) -> Option<Dialect> {
    match agent {
        // Both Pi-compatible backends share the managed-session bridge.
        "pi" | "pi-bolt" => Some(Dialect::BridgeChildEnv),
        _ => None,
    }
}

/// `(url, authorization)` as the agent would actually receive it.
fn delivered(dialect: Dialect, ep: &SessionMcpEndpoint) -> (String, String) {
    match dialect {
        Dialect::BridgeChildEnv => {
            let env = project_bridge_child_env(ep);
            let get = |key: &str| {
                env.iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            // The bridge speaks raw MCP over HTTP, so its env holds the bare
            // bearer; normalise to the header form the wire carries.
            (
                get(BRIDGE_MCP_URL_ENV),
                format!("Bearer {}", get(BRIDGE_MCP_BEARER_ENV)),
            )
        }
    }
}

/// The registered agent delivers the SAME endpoint it was resolved to — same
/// url, same principal — through the dialect its adapter uses. The bridge is a
/// dialect, not a second identity model and not a second security model.
#[test]
fn every_agent_delivers_the_session_endpoint_in_its_own_dialect() {
    let ep = SessionMcpEndpoint::at(URL, SID, SECRET).expect("principal + url");
    for spec in AGENT_PROBE_SPECS {
        let dialect = dialect_of(spec.vendor).unwrap_or_else(|| {
            panic!(
                "agent `{}` is registered but declares no session MCP dialect — \
                 add it to `dialect_of` (and give its adapter a projection) so its \
                 managed sessions actually get the patele tool face",
                spec.vendor
            )
        });
        let (url, authorization) = delivered(dialect, &ep);
        assert_eq!(url, URL, "{} must carry the resolved url", spec.vendor);
        assert_eq!(
            authorization,
            format!("Bearer {BEARER}"),
            "{} must carry this session's principal",
            spec.vendor
        );
    }
}

/// The `tool_surface` split is exactly "global config vs managed-spawn only".
/// A bridge agent gets no global config write (red line: patele does not
/// touch pi's config) and therefore MUST get its endpoint at spawn — which is
/// why its dialect is the one that is mandatory at spawn time.
#[test]
fn bridge_agents_are_spawn_delivery_only() {
    let ep = SessionMcpEndpoint::at(URL, SID, SECRET).expect("principal + url");
    for spec in AGENT_PROBE_SPECS {
        match spec.tool_surface {
            ToolSurfaceMode::NativeMcpConfig => {
                assert!(
                    spec.tool_surface_notice().is_none(),
                    "{}: native config agents advertise no bridge caveat",
                    spec.vendor
                );
                assert_ne!(
                    dialect_of(spec.vendor),
                    Some(Dialect::BridgeChildEnv),
                    "{}: a native-config agent must not use the bridge dialect",
                    spec.vendor
                );
            }
            ToolSurfaceMode::ManagedSessionBridge => {
                assert_eq!(
                    dialect_of(spec.vendor),
                    Some(Dialect::BridgeChildEnv),
                    "{}: a bridge agent has no native MCP config surface, so its \
                     endpoint can only arrive through the bridge dialect",
                    spec.vendor
                );
                let env = project_bridge_child_env(&ep);
                for key in [BRIDGE_MCP_URL_ENV, BRIDGE_MCP_BEARER_ENV] {
                    let value = env
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.as_str())
                        .unwrap_or_default();
                    assert!(
                        !value.is_empty(),
                        "{}: `{key}` is mandatory for a managed spawn",
                        spec.vendor
                    );
                }
            }
        }
    }
}

/// No principal → no tool face, uniformly. A session without a per-session
/// secret must not be handed an unauthenticated endpoint in ANY dialect.
#[test]
fn a_session_without_a_principal_gets_no_endpoint() {
    assert!(SessionMcpEndpoint::at(URL, SID, "").is_none());
    assert!(SessionMcpEndpoint::at(URL, "", SECRET).is_none());
    assert!(SessionMcpEndpoint::at("", SID, SECRET).is_none());
}
