//! A cloud's container service: its CLI, and on AWS the Session Manager plugin.

use super::*;

#[test]
fn a_clouds_container_service_needs_its_cli_and_on_aws_the_session_manager_plugin() {
    let containers = |cloud| Uses::terraform(Target::CloudContainers { cloud }).requirements();
    assert_eq!(
        containers(Cloud::Aws),
        [tool(Dependency::Terraform), tool(Dependency::Awscli), tool(Dependency::SessionManagerPlugin)]
    );
    assert_eq!(
        containers(Cloud::Azure),
        [tool(Dependency::Terraform), tool(Dependency::Azurecli)],
        "its exec is the CLI's own"
    );
    assert_eq!(
        containers(Cloud::Gcp),
        [tool(Dependency::Terraform), tool(Dependency::Gcloud)],
        "Cloud Run has no exec"
    );
    assert_eq!(Requirement::for_program("session-manager-plugin"), Some(tool(Dependency::SessionManagerPlugin)));
    let json = serde_json::to_value(Target::CloudContainers { cloud: Cloud::Aws }).unwrap();
    assert_eq!(json, serde_json::json!({"kind": "cloudContainers", "cloud": "aws"}));
    assert_eq!(
        serde_json::to_value(tool(Dependency::SessionManagerPlugin)).unwrap(),
        serde_json::json!({"kind": "tool", "dependency": "session-manager-plugin"})
    );
}
