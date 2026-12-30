// discourse-ai's conversations with the bot: the panel that lists them in
// the sidebar's place (services/ai-conversations-sidebar-manager.js) and
// the page that starts one (components/ai-bot-conversations.gjs with
// ai-agent-llm-selector.gjs, or ai-bot-conversations-preview.gjs for a
// visitor). The server draws the frame of each (src/plugins/ai/ai_bot/
// page.rs) with its data in #ai-conversations-data and
// #ai-bot-conversations-data. The conversations are kept across boosted
// navigations, as the Ember service keeps them.
(function () {
  "use strict";

  if (!Discourse.once("ai-conversations")) {
    return;
  }

  var PATH = "/discourse-ai/ai-bot/conversations";
  var PANEL = ".sidebar-sections.ai-conversations-panel";
  var PER_PAGE = 40;
  var DAY_MS = 86400000;
  var DRAFT_KEY = "discourse_ai-bot-conversations-draft";
  var EXIT_KEY = "discourse_ai-conversations-exit";
  var STORE = "discourse_";

  function basePath() {
    var meta = document.querySelector('meta[name="discourse-base-uri"]');
    return meta ? meta.content : "";
  }

  function readJson(id) {
    var el = document.getElementById(id);
    return el ? JSON.parse(el.textContent) : null;
  }

  // Storage that is blocked keeps nothing, and the page goes on.
  function stored(storage, key) {
    try {
      return window[storage].getItem(key);
    } catch (e) {
      return null;
    }
  }

  function store(storage, key, value) {
    try {
      if (value === null) {
        window[storage].removeItem(key);
      } else {
        window[storage].setItem(key, value);
      }
    } catch (e) {
      // As above.
    }
  }

  function csrfHeaders() {
    var headers = {};
    try {
      headers = JSON.parse(document.body.getAttribute("hx-headers") || "{}");
    } catch (e) {
      // No token: the server refuses the request and says so.
    }
    headers["X-Requested-With"] = "XMLHttpRequest";
    headers.Accept = "application/json";
    return headers;
  }

  function escapeHtml(s) {
    return String(s === null || s === undefined ? "" : s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function icon(name, extra) {
    return (
      '<svg class="fa d-icon d-icon-' + name + " svg-icon fa-width-auto" + (extra ? " " + extra : "") +
      ' svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#' +
      name + '"></use></svg>'
    );
  }

  // popupAjaxError
  function showError(error) {
    var message = String((error && error.message) || error);
    if (Discourse.dialog) {
      Discourse.dialog.alert(message);
    } else {
      window.alert(message);
    }
  }

  function ajax(method, path, form) {
    var options = { method: method, credentials: "same-origin", headers: csrfHeaders() };
    if (form) {
      options.headers["Content-Type"] = "application/x-www-form-urlencoded";
      options.body = new URLSearchParams(form).toString();
    }
    return fetch(basePath() + path, options).then(function (response) {
      return response
        .json()
        .catch(function () {
          return {};
        })
        .then(function (body) {
          if (!response.ok) {
            throw new Error((body.errors || [response.statusText || response.status]).join("\n"));
          }
          return body;
        });
    });
  }

  // The conversations (AiConversationsSidebarManager).
  var data = null;
  var topics = [];
  var nextPage = 0;
  var hasMore = true;
  var loaded = false;
  var fetching = false;
  // The page before had the panel too, so where it leads out stays.
  var inPanel = false;
  // A conversation's menu is open: the list is redrawn once it closes, as a
  // float left without its trigger never finishes closing. Only when it
  // changed: the link the menu gives the focus back to would go too.
  var menuOpen = false;
  var changedMeanwhile = false;

  function str(name) {
    return (data && data.strings[name]) || "";
  }

  // The panel in the page, and in the mobile view the one the hamburger
  // opens from its template.
  function roots() {
    var found = [document];
    var template = document.getElementById("hamburger-dropdown");
    if (template) {
      found.push(template.content);
    }
    return found;
  }

  function each(selector, fn) {
    roots().forEach(function (root) {
      root.querySelectorAll(selector).forEach(fn);
    });
  }

  function dedupe(list) {
    var seen = {};
    return list.filter(function (topic) {
      if (seen[topic.id]) {
        return false;
      }
      seen[topic.id] = true;
      return true;
    });
  }

  // _rebuildSections: the starred ones, then the rest by their last post.
  function sections() {
    var now = Date.now();
    var time = function (value) {
      return value ? new Date(value).getTime() : now;
    };
    var starred = topics
      .filter(function (t) {
        return t.ai_conversation_starred;
      })
      .sort(function (a, b) {
        return (
          time(b.ai_conversation_starred_at || b.last_posted_at) -
          time(a.ai_conversation_starred_at || a.last_posted_at)
        );
      });
    var out = [
      { name: "starred-conversations", title: escapeHtml(str("starred")), topics: starred },
      { name: "today", title: escapeHtml(str("today")), topics: [] },
    ];
    topics
      .filter(function (t) {
        return !t.ai_conversation_starred;
      })
      .sort(function (a, b) {
        return time(b.last_posted_at) - time(a.last_posted_at);
      })
      .forEach(function (topic) {
        var posted = time(topic.last_posted_at);
        var days = Math.floor((now - posted) / DAY_MS);
        var name;
        var title;
        if (days <= 1) {
          name = "today";
        } else if (days <= 7) {
          name = "last-7-days";
          title = escapeHtml(str("last_7_days"));
        } else if (days <= 30) {
          name = "last-30-days";
          title = escapeHtml(str("last_30_days"));
        } else {
          var date = new Date(posted);
          name = date.getFullYear() + "-" + date.getMonth();
          // autoUpdatingRelativeAge, which dates.js draws.
          title = '<span class="relative-date date" data-time="' + posted + '" data-format="medium"></span>';
        }
        var section = out.find(function (s) {
          return s.name === name;
        });
        if (!section) {
          section = { name: name, title: title, topics: [] };
          out.push(section);
        }
        section.topics.push(topic);
      });
    return out.filter(function (s) {
      return s.name !== "starred-conversations" || s.topics.length > 0;
    });
  }

  // _conversationLink, as SectionLink draws it.
  function linkHtml(topic) {
    var name = "ai-conversation-" + topic.id;
    var title = escapeHtml(topic.title);
    var menu = escapeHtml(str("open_conversation_menu"));
    return (
      '<li class="sidebar-section-link-wrapper" data-list-item-name="' + name + '"><a class="' +
      (data.topic_id === topic.id ? "active " : "") +
      "sidebar-section-link sidebar-row ai-conversation-sidebar__link " + name +
      (topic.ai_conversation_starred ? " ai-conversation-sidebar__link--starred" : "") +
      '" title="' + title + '" data-link-name="' + name + '" href="' +
      escapeHtml(basePath() + "/t/" + topic.slug + "/" + topic.id + "/" + (topic.last_read_post_number || 0)) +
      '"><span class="sidebar-section-link-content-text">' + title +
      '</span><span class="sidebar-section-link-hover"><button aria-label="' + menu +
      '" class="sidebar-section-hover-button btn-flat" title="' + menu + '" type="button" data-topic-id="' +
      topic.id + '">' + icon("ellipsis-vertical", "hover-icon") + "</button></span></a></li>"
    );
  }

  function sectionHtml(section) {
    var id = "sidebar-section-content-" + section.name;
    var links = section.topics.length
      ? section.topics.map(linkHtml).join("")
      : '<div class="ai-bot-sidebar-empty-state">' + escapeHtml(str("sidebar_empty")) + "</div>";
    return (
      '<div class="sidebar-section sidebar-section-wrapper sidebar-section--expanded" data-section-name="' +
      section.name + '"><div class="sidebar-section-header-wrapper sidebar-row"><button aria-controls="' + id +
      '" aria-expanded="true" class="btn no-text sidebar-section-header sidebar-section-header-collapsable btn-transparent" title="' +
      escapeHtml(str("toggle_section")) + '" type="button"><span class="sidebar-section-header-caret">' +
      icon("angle-down") + '</span><span class="sidebar-section-header-text">' + section.title +
      '</span></button></div><ul class="sidebar-section-content" id="' + id + '">' + links + "</ul></div>"
    );
  }

  function draw() {
    if (menuOpen) {
      changedMeanwhile = true;
      return;
    }
    if (!data || !data.user_id || !loaded) {
      return;
    }
    var html = sections().map(sectionHtml).join("");
    each(PANEL, function (panel) {
      var scrollTop = panel.scrollTop;
      panel.innerHTML = html;
      panel.querySelectorAll(".sidebar-section").forEach(function (section) {
        var name = section.dataset.sectionName;
        // expandActiveSection: the one with the open conversation is open.
        if (
          stored("localStorage", STORE + "sidebar-section-" + name + "-collapsed") === "true" &&
          !section.querySelector(".active")
        ) {
          Discourse.setSidebarSectionExpanded(section, false);
        }
      });
      // The links are new to htmx (a template's are when it is opened).
      if (window.htmx && panel.isConnected) {
        window.htmx.process(panel);
      }
      panel.scrollTop = scrollTop;
    });
    document.body.classList.toggle("has-empty-ai-conversations-sidebar", topics.length === 0);
  }

  function fetchConversations() {
    if (fetching || !hasMore) {
      return;
    }
    fetching = true;
    ajax("GET", PATH + ".json?page=" + nextPage + "&per_page=" + PER_PAGE)
      .then(function (list) {
        // What this browser changed meanwhile is ahead of the answer.
        topics = dedupe(topics.concat(list.conversations || []));
        nextPage += 1;
        hasMore = list.meta.has_more;
      })
      .catch(function (error) {
        hasMore = false;
        showError(error);
      })
      .then(function () {
        fetching = false;
        loaded = true;
        draw();
      });
  }

  function updateTopic(id, changes) {
    topics = topics.map(function (topic) {
      return topic.id === id ? Object.assign({}, topic, changes) : topic;
    });
    draw();
  }

  // updateConversationStarred: shown at once, and put back when refused.
  function setStarred(topic, starred) {
    var before = {
      ai_conversation_starred: !!topic.ai_conversation_starred,
      ai_conversation_starred_at: topic.ai_conversation_starred_at || null,
    };
    updateTopic(topic.id, {
      ai_conversation_starred: starred,
      ai_conversation_starred_at: starred ? new Date().toISOString() : null,
    });
    return ajax("PUT", PATH + "/" + topic.id + "/starred.json", { starred: starred }).then(
      function (body) {
        updateTopic(topic.id, { ai_conversation_starred: body.starred });
      },
      function (error) {
        updateTopic(topic.id, before);
        showError(error);
      }
    );
  }

  // AiConversationSidebarContextMenu, by its button or, for a right click
  // (showSidebarLinkMenu), by the link.
  function openMenu(id, trigger, options) {
    var topic = topics.find(function (t) {
      return t.id === id;
    });
    if (!topic) {
      return;
    }
    var starred = !!topic.ai_conversation_starred;
    var label = escapeHtml(str(starred ? "unstar_conversation" : "star_conversation"));
    var menu = document.createElement("ul");
    menu.className = "dropdown-menu ai-conversation-sidebar-link-menu";
    menu.innerHTML =
      '<li class="dropdown-menu__item"><button class="btn btn-icon-text ai-conversation-sidebar-link-menu__star-conversation" title="' +
      label + '" type="button">' + icon(starred ? "star" : "far-star") + '<span class="d-button-label">' + label +
      "</span></button></li>";
    // canShare
    if (Discourse.aiShare && Discourse.aiShare.allowed()) {
      menu.insertAdjacentHTML(
        "beforeend",
        '<li class="dropdown-menu__item"><button class="btn btn-icon-text ai-conversation-sidebar-link-menu__share-conversation" title="' +
          escapeHtml(str("share_title")) + '" type="button">' + icon("share-nodes") + '<span class="d-button-label">' +
          escapeHtml(str("share_name")) + "</span></button></li>"
      );
      menu.querySelector(".ai-conversation-sidebar-link-menu__share-conversation").addEventListener("click", function () {
        instance.close().then(function () {
          Discourse.aiShare.conversation(topic.id);
        });
      });
    }
    var instance;
    menu.querySelector("button").addEventListener("click", function () {
      instance.close().then(function () {
        setStarred(topic, !starred);
      });
    });
    menuOpen = true;
    changedMeanwhile = false;
    instance = Discourse.float.menu(trigger, Object.assign({
      identifier: "ai-conversation-menu",
      ariaLabel: str("open_conversation_menu"),
      modalForMobile: true,
      placement: "right",
      onClose: function () {
        menuOpen = false;
        if (changedMeanwhile) {
          draw();
        }
      },
      content: menu,
    }, options));
  }

  function isForum(url) {
    if (data.homepage && url.split(/[?#]/, 1)[0] === basePath() + "/") {
      return false;
    }
    return url.indexOf(basePath() + "/discourse-ai") !== 0;
  }

  // _captureLastKnownAppURL: the page the conversations were opened from is
  // where the header icon and Back to forum lead.
  function setExit() {
    if (!inPanel && Discourse.previousUrl && isForum(Discourse.previousUrl)) {
      store("sessionStorage", EXIT_KEY, Discourse.previousUrl);
    }
    var exit = stored("sessionStorage", EXIT_KEY);
    if (!exit) {
      return;
    }
    // htmx keeps the href a boosted link had when it was processed.
    function lead(link) {
      link.setAttribute("href", exit);
      if (window.htmx) {
        window.htmx.process(link);
      }
    }
    each(".sidebar-sections__back-to-forum", lead);
    document.querySelectorAll(".d-header .ai-bot-button").forEach(lead);
  }

  function login() {
    var button = document.querySelector(".d-header .login-button");
    if (button) {
      button.click();
    } else {
      window.location.assign(basePath() + "/login");
    }
  }

  function takeDraft() {
    var draft = stored("sessionStorage", DRAFT_KEY);
    store("sessionStorage", DRAFT_KEY, null);
    return draft;
  }

  function input() {
    return document.getElementById("ai-bot-conversations-input");
  }

  // _autoExpandTextarea
  function autoExpand(textarea) {
    textarea.style.height = "auto";
    textarea.style.height = textarea.scrollHeight + "px";
    var max = parseInt(getComputedStyle(textarea).maxHeight, 10);
    textarea.style.overflowY = textarea.scrollHeight > max ? "auto" : "hidden";
  }

  // AiBotConversationsPreview
  function setupPreview(textarea) {
    textarea.value = stored("sessionStorage", DRAFT_KEY) || "";
    textarea.addEventListener("input", function () {
      store("sessionStorage", DRAFT_KEY, textarea.value.trim() ? textarea.value : null);
    });
    textarea.addEventListener("keydown", function (event) {
      if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
        event.preventDefault();
        login();
      }
    });
    document.querySelector(".ai-conversation-submit").addEventListener("click", login);
  }

  // slugify (discourse/lib/utilities)
  function slugify(s) {
    return String(s)
      .trim()
      .toLowerCase()
      .normalize("NFD")
      .replace(/[\u0300-\u036f]/g, "")
      .replace(/\s+/g, "-")
      .replace(/[^\w-]+/g, "")
      .replace(/--+/g, "-")
      .replace(/^-+|-+$/g, "");
  }

  function byName(options, name) {
    var slug = slugify(name);
    return (
      options.find(function (o) {
        return o.name === name;
      }) ||
      (slug &&
        options.find(function (o) {
          return slugify(o.name) === slug;
        })) ||
      null
    );
  }

  // A name's slug, unless another option shares it.
  function nameParam(options, name) {
    if (!name) {
      return null;
    }
    var slug = slugify(name);
    var shared = options.filter(function (o) {
      return slugify(o.name) === slug;
    });
    return (shared.length < 2 && slug) || name;
  }

  // AiAgentLlmSelector: the agent and the model, remembered from one
  // conversation to the next, or the ones the url names.
  function Selector(page, root, changed) {
    var self = this;
    this.page = page;
    this.root = root;
    this.changed = changed;
    this.bots = (page.agents || []).filter(function (a) {
      return a.allow_personal_messages && a.username;
    });
    this.models = (page.models || [])
      .map(function (m) {
        return { id: m.id, name: m.display_name || "", legacy: m.legacy_user_id };
      })
      .sort(function (a, b) {
        return a.name.localeCompare(b.name);
      });
    this.agent = null;
    this.model = null;
    if (!this.bots.length) {
      return;
    }
    var params = new URLSearchParams(window.location.search);
    var saved = function (key) {
      return parseInt(stored("localStorage", STORE + key), 10);
    };
    var find = function (list, id) {
      return (
        list.find(function (o) {
          return o.id === id;
        }) || null
      );
    };
    this.agent =
      (params.get("agent") && byName(this.bots, params.get("agent"))) ||
      find(this.bots, saved("ai_agent_selector_id")) ||
      this.bots[0];
    var legacy = saved("ai_llm_selector_id");
    // A model the url names that is not there leaves none chosen.
    this.preferred =
      params.get("llm") && !this.agent.force_default_llm
        ? byName(this.models, params.get("llm"))
        : find(this.models, saved("ai_llm_selector_model_id")) ||
          this.models.find(function (m) {
            return m.legacy === legacy;
          }) ||
          this.models[0] ||
          null;
    this.missing = !this.preferred && !!params.get("llm") && this.models.length > 0;
    if (this.preferred) {
      store("localStorage", STORE + "ai_llm_selector_model_id", this.preferred.id);
    }
    this.modelForAgent();
    root.addEventListener("click", function (event) {
      var row = event.target.closest(".select-kit-row");
      if (row) {
        self.choose(row);
      }
    });
    root.addEventListener("keydown", function (event) {
      self.onKeydown(event);
    });
    root.addEventListener("input", function (event) {
      if (event.target.closest(".filter-input")) {
        Discourse.comboBox.filterRows(event.target.closest("details"), event.target.value);
      }
    });
    this.draw();
  }

  Selector.prototype.modelForAgent = function () {
    if (this.agent.external_bot) {
      this.model = null;
    } else if (this.agent.force_default_llm) {
      this.model = this.agent.default_llm_id;
    } else {
      this.model = this.preferred ? this.preferred.id : null;
    }
  };

  Selector.prototype.ready = function () {
    return !!this.agent && (this.agent.external_bot || !this.models.length || !!this.model);
  };

  Selector.prototype.showsModels = function () {
    return (
      !this.agent.force_default_llm &&
      !this.agent.external_bot &&
      (this.models.length > 1 || this.missing)
    );
  };

  Selector.prototype.choose = function (row) {
    var id = Number(row.dataset.value);
    var match = function (o) {
      return o.id === id;
    };
    if (row.closest(".agent-llm-selector__agent-dropdown")) {
      this.agent = this.bots.find(match);
      store("localStorage", STORE + "ai_agent_selector_id", id);
      if (!this.preferred) {
        this.preferred = this.models[0] || null;
      }
    } else {
      this.preferred = this.models.find(match);
      store("localStorage", STORE + "ai_llm_selector_model_id", id);
    }
    this.missing = false;
    this.modelForAgent();
    var agents = !!row.closest(".agent-llm-selector__agent-dropdown");
    this.draw();
    var summary = this.root.querySelector(
      agents ? ".agent-llm-selector__agent-dropdown summary" : ".agent-llm-selector__llm-dropdown summary"
    );
    if (summary) {
      summary.focus();
    }
  };

  // SelectKit's keys: arrows through the rows, Enter picks, Escape closes.
  Selector.prototype.onKeydown = function (event) {
    var details = event.target.closest("details");
    if (!details) {
      return;
    }
    var row = event.target.closest(".select-kit-row");
    if (event.key === "Escape" && details.open) {
      event.preventDefault();
      details.open = false;
      details.querySelector("summary").focus();
    } else if ((event.key === "Enter" || event.key === " ") && row) {
      event.preventDefault();
      this.choose(row);
    } else if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      details.open = true;
      var rows = Array.prototype.filter.call(details.querySelectorAll(".select-kit-row"), function (r) {
        return !r.hidden && r.style.display !== "none";
      });
      if (!rows.length) {
        return;
      }
      var at = rows.indexOf(row);
      if (at === -1) {
        at = rows.findIndex(function (r) {
          return r.classList.contains("is-selected");
        });
      } else {
        at += event.key === "ArrowDown" ? 1 : -1;
      }
      rows[(at + rows.length) % rows.length].focus();
    }
  };

  // AgentLlmDropdown, a DropdownSelectBox with a heading over its rows.
  Selector.prototype.dropdown = function (name, options, selected, heading, filterable) {
    var current = options.find(function (o) {
      return o.id === selected;
    });
    var label = escapeHtml(current ? current.name : "");
    var strings = this.page.strings;
    var settings = this.page.admin
      ? '<a aria-label="' + escapeHtml(heading.settings) + '" class="agent-llm-selector__menu-settings" href="' +
        basePath() + heading.path + '" title="' + escapeHtml(heading.settings) + '">' + icon("wrench") + "</a>"
      : "";
    var rows = options
      .map(function (option, index) {
        var is = option.id === selected;
        var text = escapeHtml(option.name);
        return (
          '<li aria-checked="' + is + '" role="menuitemradio" data-index="' + index + '" data-name="' + text +
          '" data-value="' + option.id + '" title="' + text + '" tabindex="0" class="select-kit-row' +
          (is ? " is-selected" : "") + ' dropdown-select-box-row"><div class="texts"><span class="name">' + text +
          "</span>" + (option.description ? '<span class="desc">' + escapeHtml(option.description) + "</span>" : "") +
          "</div></li>"
        );
      })
      .join("");
    var filter = filterable
      ? '<div class="select-kit-filter"><input class="filter-input" autocomplete="off" placeholder="' +
        escapeHtml(strings.filter) + '" spellcheck="false" type="search">' + icon("magnifying-glass", "filter-icon") +
        "</div>"
      : "";
    return (
      '<details class="select-kit single-select dropdown-select-box ' + name + (current ? " has-selection" : "") +
      '"><summary aria-label="' + label + '" name="' + label + '" data-name="' + label + '"' +
      (current ? ' data-value="' + selected + '"' : "") +
      ' tabindex="0" class="select-kit-header single-select-header dropdown-select-box-header btn btn-icon-text"><div class="select-kit-header-wrapper">' +
      icon("angle-down") + '<div class="select-kit-selected-name selected-name choice" data-name="' + label +
      '" title="' + label + '"><span class="name">' + label +
      '</span></div>&#8203;</div></summary><div class="select-kit-body">' + filter +
      '<div class="agent-llm-selector__menu-heading"><span>' + escapeHtml(heading.label) + "</span>" + settings +
      '</div><ul aria-live="polite" class="select-kit-collection" role="menu">' + rows + "</ul></div></details>"
    );
  };

  Selector.prototype.draw = function () {
    var strings = this.page.strings;
    var html = "";
    var agents = this.bots.length > 1;
    if (agents) {
      html +=
        '<div class="agent-llm-selector__selection-wrapper gpt-agent">' +
        this.dropdown(
          "agent-llm-selector__agent-dropdown",
          this.bots,
          this.agent.id,
          { label: strings.agent_heading, settings: strings.manage_agents, path: "/admin/plugins/discourse-ai/ai-agents" },
          this.bots.length > 8
        ) +
        "</div>";
    }
    var models = this.showsModels();
    if (models) {
      html +=
        '<div class="agent-llm-selector__selection-wrapper llm-selector">' +
        this.dropdown(
          "agent-llm-selector__llm-dropdown",
          this.models,
          this.model,
          { label: strings.model_heading, settings: strings.manage_models, path: "/admin/plugins/discourse-ai/ai-models" },
          false
        ) +
        "</div>";
    }
    this.root.innerHTML = html;
    this.root.querySelectorAll("details").forEach(function (details) {
      details.addEventListener("toggle", function () {
        Discourse.comboBox.expanded(details);
        if (details.open) {
          Discourse.comboBox.float(details);
        }
      });
    });
    if (window.htmx) {
      window.htmx.process(this.root);
    }

    // notifySelectionChanged: the choice in the url, replaced in place.
    var self = this;
    var model = null;
    if (this.agent.force_default_llm) {
      model = this.agent.default_llm_name;
    } else if (models) {
      var chosen = this.models.find(function (m) {
        return m.id === self.model;
      });
      model = chosen && chosen.name;
    }
    var url = new URL(window.location.href);
    [
      ["llm", nameParam(this.models, model)],
      ["agent", agents ? nameParam(this.bots, this.agent.name) : null],
    ].forEach(function (param) {
      if (param[1]) {
        url.searchParams.set(param[0], param[1]);
      } else {
        url.searchParams.delete(param[0]);
      }
    });
    if (url.href !== window.location.href) {
      window.history.replaceState(window.history.state, "", url.href);
    }
    this.changed();
  };

  // Picking elsewhere closes an open menu.
  document.addEventListener("click", function (event) {
    document.querySelectorAll(".agent-llm-selector details[open]").forEach(function (details) {
      if (!details.contains(event.target)) {
        details.open = false;
      }
    });
  });

  // AiBotConversations, with its service (ai-bot-conversations-hidden-submit).
  function setupPage(textarea, page) {
    var wrapper = textarea.closest(".ai-bot-conversations__input-wrapper");
    var submitButton = wrapper.querySelector(".ai-conversation-submit");
    var uploadButton = wrapper.querySelector(".ai-bot-upload-btn");
    var fileInput = document.getElementById("ai-bot-file-uploader");
    var uploadsBox = document.querySelector(".ai-bot-conversations__uploads-container");
    var strings = page.strings;
    var uploads = [];
    var uploading = [];
    var sending = false;
    var shiftHeld = false;
    var gone = false;
    var selector = null;

    function sync() {
      var disabled = !selector || !selector.ready();
      wrapper.classList.toggle("--disabled", disabled);
      uploadButton.disabled = disabled;
      submitButton.disabled = disabled || sending;
      submitButton.classList.toggle("is-loading", sending);
      textarea.disabled = disabled || sending;
    }

    function drawUploads() {
      if (gone) {
        return;
      }
      uploadsBox.hidden = !uploads.length && !uploading.length;
      uploadsBox.textContent = "";
      var add = function (name, progress, buttonClass, remove) {
        var box = document.createElement("div");
        box.className = "ai-bot-upload" + (progress === null ? "" : " ai-bot-upload--in-progress");
        box.innerHTML =
          '<span class="ai-bot-upload__filename">' + escapeHtml(name) + "</span>" +
          (progress === null ? "" : '<span class="ai-bot-upload__progress">' + progress + "%</span>") +
          '<button class="btn no-text btn-icon ' + buttonClass + '" type="button">' + icon("xmark") + "</button>";
        box.querySelector("button").addEventListener("click", remove);
        uploadsBox.appendChild(box);
      };
      uploads.forEach(function (upload) {
        add(upload.original_filename, null, "btn-transparent ai-bot-upload__remove", function () {
          uploads = uploads.filter(function (u) {
            return u !== upload;
          });
          drawUploads();
        });
      });
      uploading.forEach(function (upload) {
        add(upload.name, upload.progress, "btn-flat ai-bot-upload__cancel", function () {
          upload.xhr.abort();
        });
      });
    }

    function uploadFile(file, pasted) {
      var xhr = new XMLHttpRequest();
      var upload = { name: file.name, progress: 0, xhr: xhr };
      uploading.push(upload);
      drawUploads();
      var body = new FormData();
      body.append("upload_type", "ai-bot-conversation");
      if (pasted) {
        body.append("pasted", "true");
      }
      body.append("file", file, file.name);
      xhr.open("POST", basePath() + "/uploads.json");
      var headers = csrfHeaders();
      delete headers["Content-Type"];
      Object.keys(headers).forEach(function (k) {
        xhr.setRequestHeader(k, headers[k]);
      });
      xhr.upload.addEventListener("progress", function (event) {
        if (event.lengthComputable) {
          upload.progress = Math.round((event.loaded / event.total) * 100);
          drawUploads();
        }
      });
      xhr.addEventListener("loadend", function () {
        uploading = uploading.filter(function (u) {
          return u !== upload;
        });
        drawUploads();
      });
      xhr.addEventListener("load", function () {
        var json = null;
        try {
          json = JSON.parse(xhr.responseText);
        } catch (e) {
          // An error page.
        }
        if (xhr.status >= 200 && xhr.status < 300 && json && json.short_url) {
          uploads.push(json);
        } else {
          showError(json && json.errors ? json.errors.join("\n") : xhr.statusText);
        }
      });
      xhr.addEventListener("error", function () {
        showError(file.name);
      });
      xhr.send(body);
    }

    function focusInput() {
      textarea.focus();
    }

    // submitToBot
    function submit() {
      if (sending || !selector || !selector.ready()) {
        return;
      }
      if (textarea.value.length < page.min_length) {
        Discourse.dialog.alert({ message: strings.too_short, didConfirm: focusInput, didCancel: focusInput });
        return;
      }
      if (uploading.length) {
        Discourse.dialog.alert({ message: strings.uploads_in_progress });
        return;
      }
      var raw = textarea.value;
      if (uploads.length) {
        raw +=
          "\n\n" +
          uploads
            .map(function (upload) {
              return Discourse.uploadMarkdown(upload) + "\n";
            })
            .join("");
      }
      var form = {
        raw: raw,
        target_username: selector.agent.username,
        ai_agent_id: selector.agent.id,
      };
      if (selector.model) {
        form.ai_llm_model_id = selector.model;
      }
      sending = true;
      sync();
      ajax("POST", PATH + ".json", form).then(
        function (post) {
          // A post held for review has no topic to go to.
          if (!post.post_url) {
            sending = false;
            sync();
            textarea.value = "";
            autoExpand(textarea);
            showError(post.message || "");
            return;
          }
          window.location.assign(basePath() + post.post_url);
        },
        function (error) {
          sending = false;
          sync();
          showError(error);
        }
      );
    }

    textarea.addEventListener("input", function () {
      autoExpand(textarea);
    });
    textarea.addEventListener("keydown", function (event) {
      if (event.key !== "Enter" || event.defaultPrevented) {
        return;
      }
      var meta = event.metaKey || event.ctrlKey;
      // Safari's Enter that confirms an IME's text is keyCode 229.
      var composing = event.isComposing || event.keyCode === 229;
      var plain = !event.shiftKey && !meta && !event.altKey;
      if (!composing && (page.send_on_meta_enter ? meta : plain)) {
        event.preventDefault();
        event.stopPropagation();
        submit();
        return;
      }
      shiftHeld = event.shiftKey;
    });
    textarea.addEventListener("beforeinput", function (event) {
      var shift = shiftHeld;
      shiftHeld = false;
      if (event.inputType === "insertLineBreak" && !shift && !page.send_on_meta_enter) {
        event.preventDefault();
        event.stopPropagation();
        submit();
      }
    });
    textarea.addEventListener("paste", function (event) {
      var clipboard = event.clipboardData;
      if (!clipboard || !clipboard.files.length || Array.from(clipboard.types).indexOf("text/plain") !== -1) {
        return;
      }
      event.preventDefault();
      Array.from(clipboard.files).forEach(function (file) {
        uploadFile(file, true);
      });
    });
    submitButton.addEventListener("click", submit);
    uploadButton.addEventListener("click", function () {
      fileInput.click();
    });
    fileInput.addEventListener("change", function () {
      Array.from(fileInput.files).forEach(function (file) {
        uploadFile(file, false);
      });
      fileInput.value = "";
    });

    setupAutocomplete(textarea, page);
    selector = new Selector(page, document.querySelector(".agent-llm-selector"), sync);
    sync();
    var draft = takeDraft();
    if (draft) {
      textarea.value = draft;
      autoExpand(textarea);
    }
    focusInput();
    return function () {
      gone = true;
      uploading.forEach(function (upload) {
        upload.xhr.abort();
      });
    };
  }

  function setupAutocomplete(textarea, page) {
    var ac = Discourse.autocomplete;
    var handler = ac.textareaHandler(textarea, {
      inCodeBlock: function () {
        return Promise.resolve(false);
      },
    });
    var after = function () {
      textarea.focus();
      autoExpand(textarea);
    };
    if (page.mentions) {
      ac.setup(textarea, {
        key: "@",
        handler: handler,
        fixedTextareaPosition: true,
        autoSelectFirstSuggestion: true,
        render: ac.renderUsers,
        dataSource: function (term) {
          return ac.userSearch({ term: term, includeGroups: true });
        },
        transformComplete: function (found) {
          ac.validateSearchResult(found);
          return found.username || found.name;
        },
        afterComplete: after,
      });
    }
    ac.setup(
      textarea,
      ac.hashtagOptions(page.hashtag_order || [], {
        handler: handler,
        fixedTextareaPosition: true,
        afterComplete: after,
      })
    );
  }

  document.addEventListener("click", function (event) {
    if (event.target.closest(".ai-bot-anonymous-card")) {
      login();
      return;
    }
    var menu = event.target.closest(PANEL + " .sidebar-section-hover-button");
    if (menu) {
      // The button is inside the conversation's link.
      event.preventDefault();
      event.stopPropagation();
      openMenu(Number(menu.dataset.topicId), menu);
      return;
    }
    if (event.target.closest(".ai-new-question-button")) {
      var textarea = input();
      if (textarea) {
        var cloak = document.querySelector(".d-header .header-cloak");
        if (cloak) {
          cloak.click();
        }
        textarea.focus();
      } else {
        window.location.assign(basePath() + PATH);
      }
    }
  }, true);

  document.addEventListener("contextmenu", function (event) {
    var link = event.target.closest(PANEL + " .sidebar-section-link");
    var button = link && link.querySelector(".sidebar-section-hover-button");
    if (!button || event.defaultPrevented) {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    var trigger = {
      contextElement: link,
      getBoundingClientRect: function () {
        return link.getBoundingClientRect();
      },
    };
    openMenu(Number(button.dataset.topicId), trigger, {
      autofocus: true,
      focusTarget: function () {
        return link;
      },
    });
  });

  // The older conversations, as the end of the list nears.
  var scrolled = null;
  document.addEventListener(
    "scroll",
    function (event) {
      var panel = event.target;
      if (!panel.matches || !panel.matches(PANEL)) {
        return;
      }
      clearTimeout(scrolled);
      scrolled = setTimeout(function () {
        if (panel.scrollHeight - panel.scrollTop - panel.clientHeight < 200) {
          fetchConversations();
        }
      }, 100);
    },
    true
  );

  // _applyTitleUpdate
  document.addEventListener("htmx:sseBeforeMessage", function (event) {
    if (event.detail.type !== "ai-title") {
      return;
    }
    event.preventDefault();
    var message = JSON.parse(event.detail.data);
    updateTopic(message.topic_id, { title: message.title });
  });

  Discourse.onPage(function () {
    var before = data && data.user_id;
    menuOpen = false;
    data = readJson("ai-conversations-data");
    if (!data) {
      inPanel = false;
      return undefined;
    }
    if (before && before !== data.user_id) {
      topics = [];
      nextPage = 0;
      hasMore = true;
      loaded = false;
    }
    setExit();
    inPanel = true;
    if (data.user_id) {
      if (loaded) {
        draw();
      } else {
        fetchConversations();
      }
    }
    var textarea = input();
    if (!textarea) {
      return undefined;
    }
    var page = readJson("ai-bot-conversations-data");
    if (!page) {
      setupPreview(textarea);
      return undefined;
    }
    return setupPage(textarea, page);
  });
})();
