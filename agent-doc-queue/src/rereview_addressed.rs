//! Re-review request after an address response is posted (`#rereviewaddressed`).
//!
//! `#address`, `#address-pr`, and the related publishing macros post the fix
//! and the response. The dispatch brief then tells the worker to request a
//! re-review on GitHub or GitLab from the authors of what that pass fully
//! addressed. A local-only pass that does not post does not send the request.

use agent_doc_document::queue_projection::strip_priority_markers;

/// Macros that publish an address response, or the local `#address` pass that
/// records reviewer identities for that later publish.
const REREVIEW_MACROS: &[&str] = &[
    "#address",
    "#address-pr",
    "#push",
    "#resolve",
    "#adversarial-pr",
];

/// Binding step for an address that posts to GitHub or GitLab (`#rereviewaddressed`).
///
/// It does not paint a review-requested status. That marker is a separate
/// observation of the forge.
pub const REREVIEW_ADDRESSED_RULE: &str = "Re-review after address (#rereviewaddressed): once this pass has published the addressed changes on the existing pull-request or merge-request head and posted the address response, request a re-review from the authors of the reviews, inline threads, and conversation comments this pass fully addressed. Do this on GitHub and on GitLab. A local-only pass that does not publish or post, including a `#address` that leaves threads open for a later publishing pass, records those reviewer identities and does not send the request. `#address-pr`, `#push` when it answered reviews, `#resolve`, and the `#adversarial-pr` fixer send the request only after that response is visible on the forge. Take GitHub logins or GitLab `@username`s from those addressed reviews and threads. Exclude the pull-request or merge-request author, the authenticated account, bots and accounts the forge cannot request, and reviewers whose items this pass did not fully address. Deduplicate case-insensitively per forge, pull or merge request, and full head SHA. Re-query the head and the requested reviewers immediately before sending. Skip anyone already requested, anyone who already reviewed that SHA, and anyone already recorded as re-requested on that SHA in the address response. If the head changed, verify the fixes on the new head before sending. On GitHub, send each remaining login separately with `gh api --method POST repos/OWNER/REPO/pulls/NUMBER/requested_reviewers/rerequest -f 'reviewers[]=LOGIN'` so existing user and team requests stay. On GitLab, post one merge-request note whose body is only `/request_review @username` lines, one per remaining reviewer; that quick action re-requests without replacing other reviewers. Record each confirmed request in the address response as `Re-review requested for LOGIN at HEAD_SHA` and report the outcome and SHA. If a request's result is uncertain, re-query the forge before retrying. Report an unresolved failure with the identity and the forge error. Do not approve, request changes, dismiss a review, or change a review-requested status marker.";

/// True when preset `name` or its body is an address or related publishing macro.
pub fn preset_requests_rereview(name: &str, body: Option<&str>) -> bool {
    is_rereview_macro(name) || body.is_some_and(directive_requests_rereview)
}

/// True when `item` names an address or related publishing macro in directive position.
pub fn item_requests_rereview(item: &str) -> bool {
    let text = strip_priority_markers(item);
    let text = crate::queue_continuation::mask_directive_scan(&text);
    directive_requests_rereview(&text)
}

fn is_rereview_macro(token: &str) -> bool {
    REREVIEW_MACROS
        .iter()
        .any(|name| token.eq_ignore_ascii_case(name))
}

fn directive_requests_rereview(text: &str) -> bool {
    text.split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '#' | '-' | '_')))
        .any(is_rereview_macro)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_and_publishing_macros_request_a_rereview() {
        for (name, body) in [
            ("#address", None),
            ("#address-pr", Some("publish the response")),
            ("#push", Some("commit + push")),
            ("#resolve", Some("resolve the thread")),
            ("#adversarial-pr", Some("post one review")),
            ("#Address-PR", None),
        ] {
            assert!(preset_requests_rereview(name, body), "{name}");
        }
        assert!(!preset_requests_rereview("#review", Some("review only")));
        assert!(!preset_requests_rereview("#audit", None));
    }

    #[test]
    fn a_pipeline_body_that_calls_address_or_push_requests_a_rereview() {
        let body = "#address |> #adversarial | #push";
        assert!(preset_requests_rereview(
            "#address-adversarial-push",
            Some(body)
        ));
        assert!(preset_requests_rereview(
            "#rebase-address-adversarial-push",
            Some("#rebase | #address |> #adversarial | #push"),
        ));
        assert!(!preset_requests_rereview(
            "#audit-stale",
            Some("Strike items that are done."),
        ));
    }

    #[test]
    fn directive_position_names_the_macros_and_prose_does_not() {
        for item in [
            "#address",
            "#address-pr",
            "https://github.com/sample-org/sample-repo/pull/12: #address-pr",
            "https://gitlab.example.com/g/p/-/merge_requests/3: #address",
            "https://github.com/sample-org/sample-repo/pull/12: #push",
            "https://github.com/sample-org/sample-repo/pull/12: #resolve",
            "https://github.com/sample-org/sample-repo/pull/12: #adversarial-pr",
            "fix the notes #push",
        ] {
            assert!(item_requests_rereview(item), "{item}");
        }
        for item in [
            "fix: request a re-review after #address-pr posts the response",
            "the debt was '#address-pr' on another row",
            "the debt was `#push` on another row",
            "#review the pull request",
            "do [#abc]",
        ] {
            assert!(!item_requests_rereview(item), "{item}");
        }
    }

    #[test]
    fn the_rule_names_both_forges_and_not_a_status_change() {
        assert!(REREVIEW_ADDRESSED_RULE.contains("(#rereviewaddressed)"));
        assert!(REREVIEW_ADDRESSED_RULE.contains("requested_reviewers/rerequest"));
        assert!(REREVIEW_ADDRESSED_RULE.contains("-f 'reviewers[]=LOGIN'"));
        assert!(!REREVIEW_ADDRESSED_RULE.contains("-f reviewers[]"));
        assert!(
            REREVIEW_ADDRESSED_RULE.contains("Exclude the pull-request or merge-request author")
        );
        assert!(!REREVIEW_ADDRESSED_RULE.contains("change request"));
        assert!(REREVIEW_ADDRESSED_RULE.contains("/request_review @username"));
        assert!(REREVIEW_ADDRESSED_RULE.contains("GitHub"));
        assert!(REREVIEW_ADDRESSED_RULE.contains("GitLab"));
        assert!(REREVIEW_ADDRESSED_RULE.contains("does not publish or post"));
        assert!(REREVIEW_ADDRESSED_RULE.contains("review-requested status"));
        assert!(REREVIEW_ADDRESSED_RULE.contains("Re-review requested for LOGIN at HEAD_SHA"));
    }
}
