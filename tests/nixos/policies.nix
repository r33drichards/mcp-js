# Test-only grants. The normal service policy covers local persistence, the
# execution worker and loopback HTTP. Add only what each VM exercises.
{ pkgs
, console ? false
, peers ? [ ]
, publicHttp ? false
, functions ? false
, jwks ? false
, scheduled ? false
}:
let
  service = pkgs.writeText "vm-service.rego" (
    builtins.readFile ../../policies/service.rego
    + pkgs.lib.optionalString publicHttp ''
      allow if {
          input.caller == "service"
          input.operation == "transport.resolve"
          input.metadata.host == "0.0.0.0"
          input.metadata.port == 3000
      }
      allow if {
          input.caller == "service"
          input.operation == "transport.bind"
          input.metadata.address == "0.0.0.0:3000"
      }
    ''
    + pkgs.lib.optionalString (peers != [ ]) ''
      allow if {
          input.caller == "service"
          input.operation in {
              "cluster_open", "cluster_read", "cluster_scan", "cluster_write",
              "cluster_flush", "cluster_entropy", "cluster_accept",
              "cluster_receive", "cluster_respond",
          }
      }
      allow if {
          input.caller == "service"
          input.operation == "cluster_bind"
          input.metadata.address == "0.0.0.0:4000"
      }
      allow if {
          input.caller == "service"
          input.operation == "cluster_rpc"
          input.metadata.peer in ${builtins.toJSON peers}
      }
    ''
    + pkgs.lib.optionalString functions ''
      allow if {
          input.caller == "service"
          input.operation in {"functions.open", "functions.read", "functions.write", "functions.flush"}
      }
    ''
    + pkgs.lib.optionalString jwks ''
      allow if {
          input.caller == "service"
          input.operation == "identity.jwks"
          input.metadata.origin == "http://127.0.0.1:8081"
      }
    ''
    + pkgs.lib.optionalString scheduled ''
      allow if {
          input.caller == "service"
          input.operation in {"scheduler_open", "scheduler_read", "scheduler_write", "scheduler_flush", "scheduler_entropy"}
      }
      allow if {
          input.caller == "service"
          input.operation == "scheduler_secret"
          input.metadata.reference in {"NIXOS_TEST_WORKER_TOKEN", "NIXOS_TEST_ADMISSION_TOKEN"}
      }
    ''
  );
in
{
  service.policies = [{ url = "file://${service}"; }];
} // pkgs.lib.optionalAttrs console {
  console.pre = [{ url = "inline:js:function pre(i) { return {allow: i.level === 0} }"; }];
}
