// The documentation plugin's sidebar structure tab in the category editor
// (DocCategoryIndexTab and DocCategoryIndexEditor): the mode (disabled, an
// index topic, or the editor) and, in the editor, the sections with their
// links and subsections, each renamed, moved up or down, or removed; topics
// added by id or URL, links by URL, and the category's topics the sidebar
// lacks (POST /documentation/indexes/:id/unindexed_topics) added in a batch.
// category-edit.js asks Discourse.docIndexEditor for what to send with
// the category: doc_index_topic_id, doc_index_revision and
// doc_index_sections, as the plugin's registerCategorySaveProperty does.
// Not ported from Ember: drag and drop, bulk selection, the live sidebar
// preview and the move-selection modal.
(function () {
  "use strict";

  if (!Discourse.once("doc-index-editor")) {
    return;
  }

  var MAX_SECTION_DEPTH = 3;
  var MAX_SECTIONS = 50;
  var MAX_LINKS_PER_SECTION = 200;

  function base() {
    return (document.querySelector('meta[name="discourse-base-uri"]') || {}).content || "";
  }

  function csrf() {
    return (document.querySelector('meta[name="csrf-token"]') || {}).content || "";
  }

  function escape(text) {
    var div = document.createElement("div");
    div.textContent = text == null ? "" : String(text);
    return div.innerHTML;
  }

  var root = document.querySelector(".doc-category-index-tab[data-doc-index]");
  if (!root) {
    return;
  }
  var config;
  try {
    config = JSON.parse(root.dataset.docIndex);
  } catch (_) {
    return;
  }
  var S = config.strings || {};
  var body = root.querySelector(".doc-category-index-tab__body");

  var state = {
    mode: modeOf(config.index_topic_id),
    topicId: config.index_topic_id > 0 ? config.index_topic_id : null,
    sections: (config.sections || []).map(fromConfig),
    dirty: false,
    unindexed: null,
  };

  function modeOf(id) {
    if (id > 0) {
      return "topic";
    }
    if (id === -1) {
      return "direct";
    }
    return "none";
  }

  function fromConfig(section) {
    var items = section.items
      ? section.items.map(function (item) {
          return item.type === "section" ? fromConfig(item) : linkFrom(item);
        })
      : (section.links || []).map(linkFrom);
    return { kind: "section", id: section.id, title: section.text || "", items: items };
  }

  function linkFrom(link) {
    return {
      kind: "link",
      title: link.text || "",
      href: link.href || "",
      topic_id: link.topic_id || null,
      topicTitle: link.topic_title || null,
      autoTitle: !!link.topic_id && !link.custom_title,
    };
  }

  function newSection(title) {
    return { kind: "section", id: null, title: title || "", items: [] };
  }

  function links(section) {
    return section.items.filter(function (i) {
      return i.kind === "link";
    });
  }

  function children(section) {
    return section.items.filter(function (i) {
      return i.kind === "section";
    });
  }

  function allSections(list, depth, out) {
    out = out || [];
    list.forEach(function (s) {
      out.push({ section: s, depth: depth || 1 });
      allSections(children(s), (depth || 1) + 1, out);
    });
    return out;
  }

  // The item at a path of indexes ("0", "0.2", "0.2.1").
  function at(path) {
    var parts = String(path).split(".").map(Number);
    var list = state.sections;
    var parent = null;
    var item = null;
    parts.forEach(function (i) {
      item = list[i];
      parent = list;
      list = item && item.items;
    });
    return { item: item, list: parent, index: parts[parts.length - 1] };
  }

  // validateDocIndexSections
  function validationErrors() {
    var errors = [];
    function add(e) {
      if (errors.indexOf(e) === -1) {
        errors.push(e);
      }
    }
    var entries = allSections(state.sections);
    if (entries.length > MAX_SECTIONS) {
      add(S.section_limit.replace("%{count}", MAX_SECTIONS));
    }
    entries.forEach(function (entry) {
      var s = entry.section;
      var hasChildren = children(s).length > 0;
      var hidden = (config.hidden_link_counts || {})[String(s.id)] || 0;
      if (entry.depth > MAX_SECTION_DEPTH) {
        add(S.section_depth_limit.replace("%{count}", MAX_SECTION_DEPTH));
      }
      if (links(s).length + hidden > MAX_LINKS_PER_SECTION) {
        add(S.link_limit.replace("%{count}", MAX_LINKS_PER_SECTION));
      }
      if ((s !== state.sections[0] || hasChildren) && !s.title.trim()) {
        add(S.validation_empty_section_title);
      }
      if (!s.title.trim() && links(s).length === 0 && !hasChildren && !hidden) {
        add(S.validation_empty_section);
      }
      links(s).forEach(function (l) {
        if (!l.title.trim() && !l.topic_id) {
          add(S.validation_empty_link_title);
        }
        if (!l.href.trim()) {
          add(S.validation_empty_link_url);
        }
      });
    });
    return errors;
  }

  // #buildPayload
  function payloadSections() {
    function link(l) {
      return { title: l.autoTitle ? null : l.title, href: l.href, topic_id: l.topic_id };
    }
    function section(s) {
      var data = { id: s.id, title: s.title };
      if (children(s).length) {
        data.items = s.items.map(function (i) {
          return i.kind === "section"
            ? Object.assign(section(i), { type: "section" })
            : Object.assign(link(i), { type: "link" });
        });
      } else {
        data.links = s.items.map(link);
      }
      return data;
    }
    return state.sections.map(section);
  }

  // What category-edit.js sends with the category.
  Discourse.docIndexEditor = {
    payload: function () {
      var out = { doc_index_revision: config.revision };
      if (!state.dirty) {
        out.doc_index_topic_id = config.index_topic_id;
        out.doc_index_sections = null;
        return out;
      }
      if (state.mode === "none") {
        out.doc_index_topic_id = null;
        out.doc_index_sections = "[]";
      } else if (state.mode === "topic") {
        out.doc_index_topic_id = state.topicId;
        out.doc_index_sections = null;
      } else {
        out.doc_index_topic_id = -1;
        out.doc_index_sections = JSON.stringify({ sections: payloadSections() });
      }
      return out;
    },
    errors: function () {
      return state.dirty && state.mode === "direct" ? validationErrors() : [];
    },
    changed: function () {
      return state.dirty;
    },
  };

  function changed() {
    state.dirty = true;
    render();
  }

  function button(cls, label, attrs) {
    return (
      '<button type="button" class="btn btn-default btn-small ' +
      cls +
      '"' +
      (attrs || "") +
      ">" +
      escape(label) +
      "</button>"
    );
  }

  function linkHtml(link, path) {
    return (
      '<li class="doc-category-index-editor__link" data-path="' +
      path +
      '"><input class="doc-category-index-editor__link-title" type="text" placeholder="' +
      escape(link.topic_id ? link.topicTitle || S.link_title_placeholder : S.link_title_placeholder) +
      '" value="' +
      escape(link.autoTitle ? "" : link.title) +
      '"><input class="doc-category-index-editor__link-href" type="text" placeholder="' +
      escape(S.link_url_placeholder) +
      '" value="' +
      escape(link.href) +
      '"' +
      (link.topic_id ? " readonly" : "") +
      ">" +
      button("doc-index-move-up", "↑", ' title="' + escape(S.move_up) + '"') +
      button("doc-index-move-down", "↓", ' title="' + escape(S.move_down) + '"') +
      button("doc-index-remove-link", "×", ' title="' + escape(S.remove) + '"') +
      "</li>"
    );
  }

  function sectionHtml(section, path, depth, first) {
    var html =
      '<div class="doc-category-index-editor__section' +
      (config.auto_section_id && section.id === config.auto_section_id ? " --auto-index" : "") +
      '" data-path="' +
      path +
      '" data-section-id="' +
      escape(section.id || "") +
      '"><div class="doc-category-index-editor__section-header"><input class="doc-category-index-editor__section-title" type="text" placeholder="' +
      escape(first ? S.optional_section_title : S.section_title_placeholder) +
      '" value="' +
      escape(section.title) +
      '">' +
      button("doc-index-move-up", "↑", ' title="' + escape(S.move_up) + '"') +
      button("doc-index-move-down", "↓", ' title="' + escape(S.move_down) + '"') +
      button("doc-index-remove-section", "×", ' title="' + escape(S.remove_section) + '"') +
      '</div><ul class="doc-category-index-editor__items">';
    section.items.forEach(function (item, i) {
      var p = path + "." + i;
      if (item.kind === "section") {
        html += '<li class="doc-category-index-editor__nested">' + sectionHtml(item, p, depth + 1, false) + "</li>";
      } else {
        html += linkHtml(item, p);
      }
    });
    html +=
      '</ul><div class="doc-category-index-editor__add"><input class="doc-category-index-editor__topic-input" type="text" placeholder="' +
      escape(S.select_topic) +
      '">' +
      button("doc-index-add-topic", S.add_topic) +
      button("doc-index-add-link", S.add_link) +
      (depth < MAX_SECTION_DEPTH && !(config.auto_section_id && section.id === config.auto_section_id)
        ? button("doc-index-add-subsection", S.add_subsection)
        : "") +
      "</div></div>";
    return html;
  }

  function unindexedHtml() {
    var u = state.unindexed;
    if (!u) {
      return "";
    }
    if (!u.topics.length) {
      return '<div class="doc-category-unindexed-topics"><p>' + escape(S.unindexed_none_found) + "</p></div>";
    }
    var options = '<option value="new">' + escape(S.all_topics_section) + "</option>";
    allSections(state.sections).forEach(function (entry, i) {
      if (entry.section.title) {
        options += '<option value="' + i + '">' + escape(entry.section.title) + "</option>";
      }
    });
    return (
      '<div class="doc-category-unindexed-topics"><h4>' +
      escape(S.unindexed_topics_title) +
      " (" +
      u.total +
      ')</h4><ul class="doc-category-unindexed-topics__list">' +
      u.topics
        .map(function (t) {
          return (
            '<li><label><input type="checkbox" class="doc-category-unindexed-topics__topic" value="' +
            t.id +
            '" checked> ' +
            escape(t.title) +
            "</label></li>"
          );
        })
        .join("") +
      '</ul><label>' +
      escape(S.unindexed_section_field) +
      ' <select class="doc-category-unindexed-topics__destination">' +
      options +
      "</select></label> " +
      button("btn-primary doc-category-unindexed-topics__add", S.unindexed_add_none) +
      "</div>"
    );
  }

  function render() {
    var modes = ["none", "topic", "direct"].filter(function (m) {
      return m !== "direct" || config.editor_enabled || state.mode === "direct";
    });
    var html =
      '<div class="doc-index-mode-selector"><label>' +
      escape(S.select_mode) +
      ' <select class="doc-index-mode-selector__select">' +
      modes
        .map(function (m) {
          return (
            '<option value="' +
            m +
            '"' +
            (state.mode === m ? " selected" : "") +
            ">" +
            escape(S["mode_" + m]) +
            "</option>"
          );
        })
        .join("") +
      "</select></label></div>";
    if (state.mode === "none") {
      html += '<p class="doc-index-mode-help">' + escape(S.none_mode_help) + "</p>";
    } else if (state.mode === "topic") {
      html +=
        '<p class="doc-index-mode-help">' +
        S.topic_mode_help +
        '</p><label class="doc-index-topic">' +
        escape(S.index_topic_label) +
        ' <input class="doc-index-topic__input" type="number" min="1" value="' +
        escape(state.topicId || "") +
        '"></label>';
    } else {
      html += '<div class="doc-category-index-editor">';
      if (!state.sections.length) {
        html += '<p class="doc-category-index-editor__empty">' + escape(S.empty) + "</p>";
      }
      state.sections.forEach(function (section, i) {
        html += sectionHtml(section, String(i), 1, i === 0);
      });
      var errors = state.dirty ? validationErrors() : [];
      html +=
        '<div class="doc-category-index-editor__actions">' +
        button("doc-index-add-section", S.add_section) +
        button("doc-index-add-missing", S.add_missing_topics) +
        "</div>" +
        (errors.length
          ? '<div class="doc-category-index-editor__errors alert alert-error">' +
            errors.map(escape).join("<br>") +
            "</div>"
          : "") +
        unindexedHtml() +
        "</div>";
    }
    body.innerHTML = html;
  }

  function topicIdFrom(value) {
    var v = value.trim();
    if (/^\d+$/.test(v)) {
      return Number(v);
    }
    var m = v.match(/\/t\/(?:[^/?#]+\/)?(\d+)/);
    return m ? Number(m[1]) : null;
  }

  function addTopic(path, input) {
    var id = topicIdFrom(input.value);
    if (!id) {
      return;
    }
    fetch(base() + "/t/" + id + ".json", {
      credentials: "same-origin",
      headers: { Accept: "application/json", "X-Requested-With": "XMLHttpRequest" },
    })
      .then(function (r) {
        return r.ok ? r.json() : null;
      })
      .then(function (topic) {
        if (!topic) {
          Discourse.dialog.alert(escape(S.topic_not_found));
          return;
        }
        var section = at(path).item;
        section.items.push({
          kind: "link",
          title: topic.title,
          href: "/t/" + topic.slug + "/" + topic.id,
          topic_id: topic.id,
          topicTitle: topic.title,
          autoTitle: true,
        });
        changed();
      });
  }

  // draftTopicReferences: what the sidebar already links, by id or href.
  function references() {
    var ids = [];
    var hrefs = [];
    allSections(state.sections).forEach(function (entry) {
      links(entry.section).forEach(function (l) {
        if (l.topic_id) {
          ids.push(l.topic_id);
        } else if (l.href) {
          hrefs.push(l.href);
        }
      });
    });
    return { ids: ids, hrefs: hrefs };
  }

  function loadUnindexed() {
    var refs = references();
    fetch(base() + "/documentation/indexes/" + config.category_id + "/unindexed_topics", {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": "application/json",
        Accept: "application/json",
        "X-CSRF-Token": csrf(),
        "X-Requested-With": "XMLHttpRequest",
      },
      body: JSON.stringify({ exclude_topic_ids: refs.ids, exclude_hrefs: refs.hrefs, page: 0 }),
    })
      .then(function (r) {
        return r.json();
      })
      .then(function (json) {
        state.unindexed = { topics: json.topics || [], total: json.total_count || 0 };
        render();
      });
  }

  function addUnindexed() {
    var picked = Array.prototype.map.call(
      body.querySelectorAll(".doc-category-unindexed-topics__topic:checked"),
      function (box) {
        return Number(box.value);
      }
    );
    var topics = state.unindexed.topics.filter(function (t) {
      return picked.indexOf(t.id) !== -1;
    });
    if (!topics.length) {
      return;
    }
    var destination = body.querySelector(".doc-category-unindexed-topics__destination").value;
    var section;
    if (destination === "new") {
      section = newSection(S.all_topics_section);
      state.sections.push(section);
    } else {
      section = allSections(state.sections)[Number(destination)].section;
    }
    topics.forEach(function (t) {
      section.items.push({
        kind: "link",
        title: t.title,
        href: "/t/" + t.slug + "/" + t.id,
        topic_id: t.id,
        topicTitle: t.title,
        autoTitle: true,
      });
    });
    state.unindexed = null;
    changed();
  }

  function move(path, delta) {
    var target = at(path);
    var j = target.index + delta;
    if (j < 0 || j >= target.list.length) {
      return;
    }
    var item = target.list[target.index];
    target.list[target.index] = target.list[j];
    target.list[j] = item;
    changed();
  }

  body.addEventListener("click", function (event) {
    var b = event.target.closest("button");
    if (!b) {
      return;
    }
    var holder = b.closest("[data-path]");
    var path = holder && holder.dataset.path;
    if (b.classList.contains("doc-index-add-section")) {
      state.sections.push(newSection(""));
      changed();
    } else if (b.classList.contains("doc-index-add-missing")) {
      loadUnindexed();
    } else if (b.classList.contains("doc-category-unindexed-topics__add")) {
      addUnindexed();
    } else if (b.classList.contains("doc-index-move-up")) {
      move(path, -1);
    } else if (b.classList.contains("doc-index-move-down")) {
      move(path, 1);
    } else if (b.classList.contains("doc-index-remove-link")) {
      var l = at(path);
      l.list.splice(l.index, 1);
      changed();
    } else if (b.classList.contains("doc-index-remove-section")) {
      Discourse.dialog.confirm({
        message: escape(S.confirm_remove_section),
        didConfirm: function () {
          var s = at(path);
          s.list.splice(s.index, 1);
          changed();
        },
      });
    } else if (b.classList.contains("doc-index-add-topic")) {
      addTopic(path, b.parentElement.querySelector(".doc-category-index-editor__topic-input"));
    } else if (b.classList.contains("doc-index-add-link")) {
      at(path).item.items.push({ kind: "link", title: "", href: "", topic_id: null, autoTitle: false });
      changed();
    } else if (b.classList.contains("doc-index-add-subsection")) {
      at(path).item.items.push(newSection(""));
      changed();
    }
  });

  body.addEventListener("keydown", function (event) {
    var input = event.target.closest(".doc-category-index-editor__topic-input");
    if (input && event.key === "Enter") {
      event.preventDefault();
      addTopic(input.closest("[data-path]").dataset.path, input);
    }
  });

  // Typing edits the state without drawing again (keeps the focus).
  body.addEventListener("input", function (event) {
    var el = event.target;
    var holder = el.closest("[data-path]");
    if (el.classList.contains("doc-index-topic__input")) {
      state.topicId = el.value ? Number(el.value) : null;
      state.dirty = true;
      return;
    }
    if (!holder) {
      return;
    }
    var item = at(holder.dataset.path).item;
    if (el.classList.contains("doc-category-index-editor__section-title")) {
      item.title = el.value;
    } else if (el.classList.contains("doc-category-index-editor__link-title")) {
      item.title = el.value || item.topicTitle || "";
      item.autoTitle = !!item.topic_id && !el.value;
    } else if (el.classList.contains("doc-category-index-editor__link-href")) {
      item.href = el.value;
    } else {
      return;
    }
    state.dirty = true;
  });

  body.addEventListener("change", function (event) {
    var select = event.target.closest(".doc-index-mode-selector__select");
    if (!select) {
      return;
    }
    var next = select.value;
    function apply() {
      state.mode = next;
      if (next === "topic") {
        state.topicId = config.index_topic_id > 0 ? config.index_topic_id : null;
      }
      changed();
    }
    if (state.mode === "topic" && next === "direct") {
      Discourse.dialog.confirm({
        message: escape(S.switch_to_direct_warning),
        didConfirm: apply,
        didCancel: function () {
          select.value = state.mode;
        },
      });
    } else {
      apply();
    }
  });

  render();
})();
