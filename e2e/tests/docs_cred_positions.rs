//! Docs gate for the broker credential positions. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_mentions, read_norm};

#[test]
fn install_documents_every_position_and_the_header_wording() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md",
        &doc,
        &[
            "{\"type\": \"header\", \"name\": \"<Name>\"}",
            "{\"type\": \"query\", \"param\": \"<name>\"}",
            "{\"type\": \"json_body\", \"field\": \"<name>\"}",
            "the bare string \"header\" always means `Authorization: Bearer <secret>`",
            "the object form names a header and sends the raw secret with no prefix",
            "removes every caller pair that an upstream could read as the parameter",
            "Content-Type `application/json` or a `+json` type",
            "an empty body is treated as `{}`",
            "do not combine with `\"websocket\": true`",
            "Range entries accept the same positions",
            "`query:<param>` or `json:<field>`",
        ],
    );
    assert!(
        !doc.contains("`body` and `basic` do not combine with `\"websocket\": true`."),
        "the old websocket sentence is still there"
    );
}

#[test]
fn guides_warn_that_a_query_key_can_come_back_in_responses() {
    for file in ["docs/tool-author-guide.md", "docs/capability-author-guide.md"] {
        assert_mentions(
            file,
            &read_norm(file),
            &["query:<param>", "json:<field>", "can come back in responses", "must not log or show"],
        );
    }
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &["a `Location` header or an error body", "the broker never follows redirects"],
    );
}

#[test]
fn admin_api_and_changelog_list_the_new_forms() {
    assert_mentions("ADMIN-API.md", &read_norm("docs/ADMIN-API.md"), &["body:<field>|query:<param>|json:<field>"]);
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Broker credential positions",
            "named header",
            "query parameter",
            "JSON body field",
            "`query:<param>`",
            "`json:<field>`",
        ],
    );
}
