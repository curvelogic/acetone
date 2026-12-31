//! Property test for what a run of saves leaves (Invariants #1 and #5): the
//! same maps, indexes included, as writing the last version alone gives, and as
//! `reindex` gives (spec §3.3).

use crate::common::graphs::{Graph, assert_holds, commit_change, edits, graph, init_indexed};
use crate::common::{assert_sound, workspace_manifest};
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]
    #[test]
    fn maps_kept_up_to_date_match_a_rebuild(
        base in graph(),
        steps in prop::collection::vec(edits(), 1..5),
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = init_indexed(dir.path());
        let mut now = Graph::default();
        let mut next = base.clone();
        commit_change(&repo, &now, &next, "base");
        for step in &steps {
            now = next;
            next = now.edited(step);
            let manifest = commit_change(&repo, &now, &next, "step");
            assert_holds(&repo, &manifest, &next.contents());
        }

        assert_sound(&repo);
        let kept = workspace_manifest(&repo);
        repo.reindex().expect("reindex");
        prop_assert_eq!(kept, workspace_manifest(&repo));
    }
}
