//! Golden token constants (extension-SDK spec section 7, "Wire safety" 1): captured from the PRE-move broker code, with a
//! fixed Ed25519 seed (RFC 8032 test vector 1), a fixed header (`kid` = `golden-1`) and a fixed `exp`. Ed25519 is
//! deterministic, so these bytes never change; a diff means a wire-format change.
#![allow(dead_code)]

pub const GOLDEN_KEYRING_JSON: &str = r#"{"active_kid":"golden-1","signing_key_seed":"nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A","verifying_keys":{"golden-1":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}}"#;
pub const GOLDEN_EXP: i64 = 4102444800;
pub const GOLDEN_AUDIENCE: &str = "cap-golden";

pub const GOLDEN_FULL: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSIsImtpZCI6ImdvbGRlbi0xIn0.eyJ0eXAiOiJpZGVudGl0eSIsImF1ZCI6ImNhcC1nb2xkZW4iLCJzdWIiOiIxMTExMTExMS0yMjIyLTMzMzMtNDQ0NC01NTU1NTU1NTU1NTUiLCJjaGFubmVsX2luc3RhbmNlIjoic2lnbmFsLW1haW4iLCJjb252ZXJzYXRpb25fcmVmIjoiY29udi0xIiwiZXhwIjo0MTAyNDQ0ODAwLCJjaGFubmVsX3ZlcmlmaWVkIjp0cnVlLCJjaGFubmVsX3RydXN0IjoidmVyaWZpZWQiLCJ1c2VybmFtZSI6ImFsaWNlIiwiZW1haWwiOiJhbGljZUBleGFtcGxlLnRlc3QiLCJncm91cHMiOlt7Im5hbWUiOiJvcHMiLCJzb3VyY2UiOiJsb2NhbCJ9XSwiY29udmVyc2F0aW9uX2tpbmQiOiJncm91cCIsInB1cnBvc2UiOiJ0YXNrX2V2ZW50In0.ed_UwkXtEABNfqMb5_dygHIlfvyAvuGLLRz1HB1hKtkNcciDMWX3JicxaWfIchSav9cL0JEFWgwXQCxogkBLCA";
pub const GOLDEN_PROBE: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSIsImtpZCI6ImdvbGRlbi0xIn0.eyJ0eXAiOiJpZGVudGl0eSIsImF1ZCI6ImNhcC1nb2xkZW4iLCJzdWIiOiJrdWJlY2xhdy1wcm9iZSIsImNoYW5uZWxfaW5zdGFuY2UiOiJrdWJlY2xhdy1wcm9iZSIsImNvbnZlcnNhdGlvbl9yZWYiOiJrdWJlY2xhdy1wcm9iZSIsImV4cCI6NDEwMjQ0NDgwMCwicHVycG9zZSI6InByb2JlIn0.dl5l9aqtM2XMNfpIKnUirdYSh0XT53BGm3AhW8ZvAodHtFz-rZYarQZUu6o84V-9Zpl0G_m22ou4CiXCChr8AQ";
pub const GOLDEN_BROKER: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSIsImtpZCI6ImdvbGRlbi0xIn0.eyJzdWIiOiJwIiwid29ya2xvYWQiOiJ3IiwiY3JlZHMiOlsiYzEiXSwiZXhwIjo0MTAyNDQ0ODAwLCJ0eXAiOiJicm9rZXIifQ.76lAb59xroYRRU0JyAa8Sd1Vn_VGz1084ORs6Ynah7GUkYr3kPPO7H0n5eu3sG6gfnJFPEeas7tutxTZAtb0CA";

// The decoded payloads, for readers (the tests assert the token bytes and the verified claims).
pub const GOLDEN_FULL_PAYLOAD: &str = r#"{"typ":"identity","aud":"cap-golden","sub":"11111111-2222-3333-4444-555555555555","channel_instance":"signal-main","conversation_ref":"conv-1","exp":4102444800,"channel_verified":true,"channel_trust":"verified","username":"alice","email":"alice@example.test","groups":[{"name":"ops","source":"local"}],"conversation_kind":"group","purpose":"task_event"}"#;
pub const GOLDEN_PROBE_PAYLOAD: &str = r#"{"typ":"identity","aud":"cap-golden","sub":"kubeclaw-probe","channel_instance":"kubeclaw-probe","conversation_ref":"kubeclaw-probe","exp":4102444800,"purpose":"probe"}"#;
pub const GOLDEN_BROKER_PAYLOAD: &str =
    r#"{"sub":"p","workload":"w","creds":["c1"],"exp":4102444800,"typ":"broker"}"#;
