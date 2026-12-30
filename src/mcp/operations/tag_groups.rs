//! Tools::SearchTagGroups over TagGroupSearch.

use serde_json::{Value, json};

use super::{Outcome, Reader};

type TagRow = (i32, i32, String, Option<String>);

pub async fn search(
    reader: &mut Reader<'_>,
    q: Option<&str>,
    names: Option<&[String]>,
    limit: Option<i64>,
) -> Outcome {
    let limit = limit.unwrap_or(100);
    let visible = crate::tags::visible_tag_groups_where(reader.guardian, reader.settings)?;
    let q = q.filter(|q| !crate::ruby::is_blank(q));
    let names = names.filter(|n| !n.is_empty());
    let names: Option<Vec<String>> = names.map(|n| n.iter().map(|n| n.to_lowercase()).collect());
    let groups: Vec<(i32, String)> = sqlx::query_as(&format!(
        "SELECT id, name FROM tag_groups WHERE {visible} \
         AND ($1::text IS NULL OR lower(name) ILIKE $1) \
         AND ($2::text[] IS NULL OR lower(name) = ANY($2)) ORDER BY name LIMIT $3"
    ))
    .bind(q.map(|q| format!("%{}%", crate::ruby::strip(q))))
    .bind(names)
    .bind(limit)
    .fetch_all(&mut *reader.conn)
    .await?;

    let ids: Vec<i32> = groups.iter().map(|g| g.0).collect();
    let visible = crate::tags::visible_tags_where(reader.guardian, reader.settings)?;
    let tags: Vec<TagRow> = sqlx::query_as(&format!(
        "SELECT tgm.tag_group_id, tags.id, tags.name, tags.slug FROM tags \
         JOIN tag_group_memberships tgm ON tgm.tag_id = tags.id \
         WHERE tgm.tag_group_id = ANY($1) AND tags.target_tag_id IS NULL AND {visible} \
         ORDER BY tgm.id"
    ))
    .bind(&ids)
    .fetch_all(&mut *reader.conn)
    .await?;
    let results: Vec<Value> = groups
        .iter()
        .map(|(id, name)| {
            let tags = tags.iter().filter(|t| t.0 == *id);
            let tags: Vec<Value> = tags
                .map(|(_, id, name, slug)| json!({ "id": id, "name": name, "slug": slug }))
                .collect();
            json!({ "name": name, "tags": tags })
        })
        .collect();
    let truncated = results.len() as i64 == limit;
    Ok(json!({ "results": results, "limit": limit, "truncated": truncated }))
}
