use super::*;

fn entry(id: &str, key: &str, updated_at: i64) -> CacheEntry {
    CacheEntry {
        id: id.to_owned(),
        key: key.to_owned(),
        version: "v".to_owned(),
        scope: "s".to_owned(),
        repo_id: "r".to_owned(),
        updated_at,
        location_id: format!("location-{id}"),
    }
}

fn find(index: &CacheIndex, keys: &[&str]) -> Option<(String, MatchType, bool)> {
    let scopes = ["s".to_owned()];
    let query = CacheQuery {
        primary_key: keys[0].to_owned(),
        restore_keys: keys[1..].iter().map(|&key| key.to_owned()).collect(),
        version: "v".to_owned(),
        scopes: &scopes,
        repo_id: "r",
    };
    index.find_match(&query).map(|found| {
        (
            found.entry.id.clone(),
            found.match_type,
            found.location.is_some(),
        )
    })
}

#[test]
fn matches_exact_keys_before_the_newest_prefixed_one() {
    let mut index = CacheIndex::default();
    index.insert_location(StorageLocation {
        id: "location-old".to_owned(),
        folder_name: "f".to_owned(),
        part_count: 1,
        merge_started_at: None,
        merged_at: None,
        parts_deleted_at: None,
        last_downloaded_at: None,
        size_bytes: None,
    });
    index.insert_entry(entry("old", "deps-a", 1));
    index.insert_entry(entry("newer", "deps-a-b", 3));
    index.insert_entry(entry("newest", "deps-b", 5));

    assert_eq!(
        find(&index, &["deps-a"]),
        Some(("old".to_owned(), MatchType::ExactPrimary, true)),
        "an exact key beats a newer prefixed one"
    );
    assert_eq!(
        find(&index, &["deps-"]),
        Some(("newest".to_owned(), MatchType::PrefixedPrimary, false)),
        "the newest prefixed key, dangling without its location"
    );
    assert_eq!(
        find(&index, &["other", "deps-a-"]),
        Some(("newer".to_owned(), MatchType::PrefixedRestore, false)),
        "restore keys after the primary key"
    );

    index.insert_entry(entry("old", "deps-a", 7));
    assert_eq!(
        find(&index, &["deps-"]),
        Some(("old".to_owned(), MatchType::PrefixedPrimary, true)),
        "a repointed entry replaces its old version"
    );
}
