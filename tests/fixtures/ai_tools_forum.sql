-- The forum the agents' reading tools are asked about, here and in Rails
-- (scripts/record-ai-tool-results).
INSERT INTO groups (id, name, created_at, updated_at) VALUES (9700, 'readers', now(), now());
INSERT INTO categories (id, name, name_lower, slug, user_id, topic_id, read_restricted, parent_category_id, posts_year, created_at, updated_at) VALUES
  (9700, 'animals', 'animals', 'animals', -1, NULL, false, NULL, 0, now(), now()),
  (9701, 'amazing-cat', 'amazing-cat', 'amazing-cat', -1, NULL, false, 9700, 999, now(), now()),
  (9702, 'inner room', 'inner room', 'inner-room', -1, NULL, true, NULL, 0, now(), now()),
  (9703, 'open door', 'open door', 'open-door', -1, NULL, false, 9702, 0, now(), now());
INSERT INTO category_groups (category_id, group_id, permission_type, created_at, updated_at) VALUES (9702, 9700, 3, now(), now());
INSERT INTO tags (id, name, slug, public_topic_count, staff_topic_count, created_at, updated_at) VALUES
  (9701, 'funny', 'funny', 7, 7, now(), now()), (9702, 'sad', 'sad', 9, 9, now(), now()),
  (9703, 'secret-staff', 'secret-staff', 8, 8, now(), now()), (9704, 'unused', 'unused', 0, 0, now(), now());
INSERT INTO tag_groups (id, name, created_at, updated_at) VALUES (9700, 'Staff only', now(), now());
INSERT INTO tag_group_permissions (tag_group_id, group_id, permission_type, created_at, updated_at) VALUES (9700, 3, 1, now(), now());
INSERT INTO tag_group_memberships (tag_id, tag_group_id, created_at, updated_at) VALUES (9703, 9700, now(), now());
INSERT INTO topics (id, title, fancy_title, slug, user_id, last_post_user_id, category_id, archetype, subtype, bumped_at, created_at, updated_at, deleted_at, posts_count, highest_post_number, highest_staff_post_number, views, like_count)
  SELECT t.id, t.title, t.title, t.slug, u.id, u.id, t.category, t.archetype, t.subtype, now(), now(), now(), t.gone, 2, 3, 3, 100, 10
  FROM users u, (VALUES
    (9701, 'Pistachios in the park', 'pistachios-in-the-park', 9701, 'regular', NULL, NULL::timestamp),
    (9702, 'Pistachios indoors', 'pistachios-indoors', 9702, 'regular', NULL, NULL),
    (9703, 'Pistachios between us', 'pistachios-between-us', NULL, 'private_message', 'user_to_user', NULL),
    (9704, 'Pistachios thrown away', 'pistachios-thrown-away', 9701, 'regular', NULL, now()),
    (9705, 'A very long walk', 'a-very-long-walk', 9701, 'regular', NULL, NULL)
  ) t (id, title, slug, category, archetype, subtype, gone) WHERE u.username = 'user1';
INSERT INTO topic_allowed_users (topic_id, user_id, created_at, updated_at)
  SELECT 9703, id, now(), now() FROM users WHERE username = 'user1';
INSERT INTO topic_tags (topic_id, tag_id, created_at, updated_at) VALUES
  (9701, 9701, now(), now()), (9701, 9702, now(), now()), (9701, 9703, now(), now()),
  (9702, 9701, now(), now()), (9703, 9701, now(), now());
INSERT INTO posts (id, topic_id, user_id, post_number, raw, cooked, hidden, post_type, like_count, created_at, updated_at, last_version_at, sort_order)
  SELECT p.id, p.topic, u.id, p.number, p.raw, '<p>' || p.raw || '</p>', p.hidden, p.type, 1, '2026-03-04 15:06:07.123', '2026-03-05 15:06:07.123', now(), p.number
  FROM users u, (VALUES
    (97011, 9701, 1, 'pistachio shells everywhere', false, 1),
    (97012, 9701, 2, 'somebody hid this one', true, 1),
    (97013, 9701, 3, 'whispered among staff', false, 4),
    (97021, 9702, 1, 'pistachio secrets indoors', false, 1),
    (97031, 9703, 1, 'pistachio gossip', false, 1),
    (97041, 9704, 1, 'pistachio rubbish', false, 1),
    (97051, 9705, 1, repeat('opening filler ', 700) || E'\n\nThe decisive phrase says the puppy stayed perfectly still on camera.\n\n' || repeat('closing filler ', 700), false, 1),
    (97052, 9705, 2, repeat('puppy ', 500) || E'\n\nThe aunt appeared on video while the puppy remained still on camera.\n\n' || repeat('camera ', 500), false, 1),
    (97053, 9705, 3, repeat('前の内容', 1000) || '私は日本語を勉強しています。' || repeat('後の内容', 1000), false, 1)
  ) p (id, topic, number, raw, hidden, type) WHERE u.username = 'user1';
