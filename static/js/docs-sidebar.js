// The documentation plugin's docs sidebar panel (DocCategorySidebarPanel):
// the header's toggle for every section and the links' filter, which keeps
// the links whose text or keywords match and the sections holding them,
// and shows the panel's no results description (with a search of the
// category and of the site) when nothing does. sidebar.js collapses and
// expands each section.
(function () {
  "use strict";

  if (!Discourse.once("docs-sidebar")) {
    return;
  }

  var PANEL = ".discourse-docs-sidebar-panel";

  function sections(panel) {
    return Array.prototype.slice.call(
      panel.querySelectorAll(".sidebar-section[data-section-name]")
    ).filter(function (section) {
      return section.querySelector(".sidebar-section-header-collapsable");
    });
  }

  function syncToggle(panel) {
    var button = panel.querySelector(".sidebar-toggle-all-sections");
    if (!button) {
      return;
    }
    var all = sections(panel);
    var expanded = all.every(function (section) {
      return section.classList.contains("sidebar-section--expanded");
    });
    button.title = expanded
      ? button.dataset.collapseTitle
      : button.dataset.expandTitle;
    button.classList.toggle("--collapsed", !expanded);
  }

  function setExpanded(section, expanded) {
    if (Discourse.setSidebarSectionExpanded) {
      Discourse.setSidebarSectionExpanded(section, expanded);
      return;
    }
    var button = section.querySelector(".sidebar-section-header-collapsable");
    var content = section.querySelector(".sidebar-section-content");
    section.classList.toggle("sidebar-section--expanded", expanded);
    section.classList.toggle("sidebar-section--collapsed", !expanded);
    if (button) {
      button.setAttribute("aria-expanded", expanded ? "true" : "false");
    }
    if (content) {
      content.hidden = !expanded;
    }
  }

  function escapeHtml(s) {
    return s
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#x27;");
  }

  function filterPanel(panel, value) {
    var filter = value.trim().toLowerCase();
    var any = false;
    panel.querySelectorAll(".sidebar-section-link-wrapper").forEach(function (li) {
      var link = li.querySelector(".docs-sidebar-nav-link");
      var text = link ? link.textContent.toLowerCase() : "";
      var keywords = link ? (link.dataset.keywords || "").split(/\s+/) : [];
      var match =
        !filter ||
        text.indexOf(filter) !== -1 ||
        keywords.some(function (k) {
          return k.indexOf(filter) !== -1;
        });
      li.hidden = !match;
      any = any || match;
    });
    // Innermost first, so a parent sees its children's state.
    var all = Array.prototype.slice.call(
      panel.querySelectorAll(".sidebar-section[data-section-name]")
    ).reverse();
    all.forEach(function (section) {
      var content = section.querySelector(".sidebar-section-content");
      var visible = Array.prototype.some.call(
        content ? content.children : [],
        function (child) {
          if (child.classList.contains("sidebar-section-nested")) {
            var inner = child.querySelector(".sidebar-section");
            return inner && !inner.hidden;
          }
          return !child.hidden;
        }
      );
      section.hidden = !!filter && !visible;
      var nested = section.parentElement;
      if (nested && nested.classList.contains("sidebar-section-nested")) {
        nested.hidden = section.hidden;
      }
      if (filter && visible) {
        setExpanded(section, true);
      }
    });
    var noResults = panel.querySelector(".docs-sidebar-no-results");
    if (noResults) {
      noResults.hidden = !filter || any;
      if (!noResults.hidden) {
        var searchPath = panel.dataset.searchPath || "/search";
        var categoryFilter = panel.dataset.categoryFilter || "";
        var description = (panel.dataset.noResults || "")
          .replace("%{filter}", escapeHtml(value.trim()))
          .replace(
            "%{content_search_url}",
            escapeHtml(
              searchPath +
                "?q=" +
                encodeURIComponent(value.trim() + (categoryFilter ? " " + categoryFilter : ""))
            )
          )
          .replace(
            "%{site_search_url}",
            escapeHtml(searchPath + "?q=" + encodeURIComponent(value.trim()))
          );
        noResults.querySelector(".sidebar-no-results__description").innerHTML =
          description;
      }
    }
  }

  document.addEventListener("input", function (event) {
    var input = event.target.closest(PANEL + " .sidebar-filter__input");
    if (input) {
      filterPanel(input.closest(PANEL), input.value);
    }
  });

  document.addEventListener("click", function (event) {
    var panel = event.target.closest(PANEL);
    if (!panel) {
      return;
    }
    if (event.target.closest(".sidebar-toggle-all-sections")) {
      var all = sections(panel);
      var collapse = all.every(function (section) {
        return section.classList.contains("sidebar-section--expanded");
      });
      all.forEach(function (section) {
        setExpanded(section, !collapse);
      });
      syncToggle(panel);
      return;
    }
    if (event.target.closest(".sidebar-section-header-collapsable")) {
      // sidebar.js toggled the section first.
      syncToggle(panel);
    }
  });

  document.querySelectorAll(PANEL).forEach(syncToggle);
  // The active link (scrollActiveLinkIntoView).
  var active = document.querySelector(PANEL + " .docs-sidebar-nav-link.active");
  if (active && active.scrollIntoView) {
    active.scrollIntoView({ block: "nearest" });
  }
})();
