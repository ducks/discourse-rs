// RawEmailModal (components/modal/raw-email.gjs): the incoming email
// viewer, shown by a post's via-email button (PostMetaDataEmailIndicator,
// for those in view_raw_email_allowed_groups) and by a queued post's
// envelope in the review queue (static/js/review.js):
//
//   Discourse.rawEmail.show({ id })          a post's, from
//                                            /posts/:id/raw-email.json
//   Discourse.rawEmail.show({ rawEmail })    a queued post's stored source
//
// The message's formats are core tabs (DTabs): Raw and Text as read-only
// textareas, HTML as a sandboxed frame on /posts/:id/raw-email/preview.
// Beside the tabs, Download (.eml) and, on the HTML tab, Open HTML; a
// toolbar narrower than 36rem groups the two into a DMenu. The script
// tag's data-config carries the strings and the base path.
(function () {
  "use strict";

  var Discourse = (window.Discourse = window.Discourse || {});
  if (Discourse.rawEmail) {
    return;
  }

  var script = document.currentScript;
  var config = {};
  try {
    config = JSON.parse((script && script.dataset.config) || "{}");
  } catch (e) {
    config = {};
  }
  var strings = config.strings || {};
  var base = config.base_path || "";
  var guid = 0;

  function t(key, params) {
    var text = strings[key] === undefined ? key : strings[key];
    Object.keys(params || {}).forEach(function (name) {
      text = text.split("%{" + name + "}").join(params[name]);
    });
    return text;
  }

  function icon(name) {
    return (
      '<svg class="fa d-icon d-icon-' +
      name +
      ' svg-icon fa-width-auto svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#' +
      name +
      '"></use></svg>'
    );
  }

  // lib/ajax-error extractError
  function extractError(json, response) {
    if (json) {
      if (json.errors && json.errors.length > 1) {
        return t("multiple_errors", {
          errors: json.errors
            .map(function (e, i) {
              return i + 1 + ") " + e;
            })
            .join(" "),
        });
      }
      if (json.errors && json.errors.length) {
        return t("generic_error_with_reason", { error: json.errors[0] });
      }
      if (json.error) {
        return json.error;
      }
      if (json.message) {
        return json.message;
      }
    }
    if (response && response.status >= 400) {
      return response.status + " " + (response.statusText || "");
    }
    return t("generic_error");
  }

  // Post.loadRawEmail
  function loadRawEmail(id) {
    return fetch(base + "/posts/" + id + "/raw-email.json", {
      credentials: "same-origin",
      headers: { Accept: "application/json", "X-Requested-With": "XMLHttpRequest" },
    }).then(
      function (response) {
        return response.text().then(function (text) {
          var json = null;
          try {
            json = text ? JSON.parse(text) : null;
          } catch (e) {
            // Not JSON: the status decides.
          }
          if (!response.ok) {
            throw new Error(extractError(json, response));
          }
          return json || {};
        });
      },
      function () {
        throw new Error(t("generic_error"));
      }
    );
  }

  // lib/download-blob's deliverBlobDownload, in the browser.
  function deliverBlobDownload(blob, filename) {
    var url = URL.createObjectURL(blob);
    var a = document.createElement("a");
    a.href = url;
    a.download = filename;
    a.rel = "noopener";
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    setTimeout(function () {
      URL.revokeObjectURL(url);
    }, 20000);
  }

  function setText(el, selector, text) {
    el.querySelector(selector).textContent = text;
  }

  // The Download DButton: its label unless the toolbar is compact.
  function downloadButton(extraClass, label) {
    var button = document.createElement("button");
    button.className =
      "btn " + (label ? "btn-icon-text" : "no-text btn-icon") + (extraClass ? " " + extraClass : "");
    button.title = t("raw_email.download");
    button.type = "button";
    button.dataset.emailAction = "download";
    button.innerHTML =
      icon("download") + (label ? '<span class="d-button-label"></span>' : '<span aria-hidden="true">&#8203;</span>');
    if (label) {
      setText(button, ".d-button-label", label);
    }
    return button;
  }

  // The Open HTML DButton: a link to the preview in a new tab.
  function openHtmlLink(extraClass, href) {
    var a = document.createElement("a");
    a.className = "btn btn-icon-text" + (extraClass ? " " + extraClass : "");
    a.href = href;
    a.dataset.emailAction = "open-html";
    a.rel = "noopener noreferrer";
    a.target = "_blank";
    a.innerHTML = icon("up-right-from-square") + '<span class="d-button-label"></span>';
    setText(a, ".d-button-label", t("raw_email.open_html"));
    return a;
  }

  // EmailSource: the selectable source of a format.
  function emailSource(label, value) {
    var textarea = document.createElement("textarea");
    textarea.setAttribute("aria-label", label);
    textarea.className = "incoming-email-raw";
    textarea.readOnly = true;
    textarea.spellcheck = false;
    textarea.value = value;
    return textarea;
  }

  function show(model) {
    var id = model.id;
    var state = { tab: "raw", compact: false, lastFocusedAction: "download", menu: null };
    var modalEl = null;
    var observer = null;

    function previewUrl() {
      return state.tab === "html_part" ? base + "/posts/" + id + "/raw-email/preview" : null;
    }

    function downloadEmail(raw) {
      var filename = id ? "incoming-email-" + id + ".eml" : "incoming-email.eml";
      try {
        deliverBlobDownload(new Blob([raw], { type: "message/rfc822" }), filename);
      } catch (e) {
        if (Discourse.dialog) {
          Discourse.dialog.alert(t("generic_error"));
        }
      }
    }

    function closeMenu() {
      if (state.menu) {
        state.menu.close({ focusTrigger: false });
        state.menu = null;
      }
    }

    function renderActions(actions, email) {
      closeMenu();
      actions.textContent = "";
      var href = previewUrl();
      if (state.compact && href) {
        var trigger = document.createElement("button");
        trigger.className =
          "btn no-text btn-icon fk-d-menu__trigger incoming-email-actions-trigger btn-default btn-small";
        trigger.setAttribute("aria-expanded", "false");
        trigger.dataset.identifier = "incoming-email-actions";
        trigger.dataset.trigger = "";
        trigger.title = t("more_options");
        trigger.type = "button";
        trigger.innerHTML = icon("ellipsis") + '<span aria-hidden="true">&#8203;</span>';
        trigger.addEventListener("click", function () {
          if (state.menu && state.menu.expanded) {
            closeMenu();
            return;
          }
          var list = document.createElement("ul");
          list.className = "dropdown-menu";
          var downloadItem = document.createElement("li");
          downloadItem.className = "dropdown-menu__item";
          var download = downloadButton("", t("raw_email.download"));
          download.addEventListener("click", function () {
            closeMenu();
            downloadEmail(email.raw_email);
          });
          downloadItem.appendChild(download);
          var openItem = document.createElement("li");
          openItem.className = "dropdown-menu__item";
          var open = openHtmlLink("", href);
          open.addEventListener("click", closeMenu);
          openItem.appendChild(open);
          list.appendChild(downloadItem);
          list.appendChild(openItem);
          state.menu = Discourse.float.menu(trigger, {
            identifier: "incoming-email-actions",
            placement: "bottom-end",
            content: list,
            outlet: modalEl && modalEl.querySelector(".d-modal__float-outlet"),
          });
        });
        actions.appendChild(trigger);
      } else {
        var button = downloadButton("btn-default btn-small", state.compact ? null : t("raw_email.download"));
        button.addEventListener("click", function () {
          downloadEmail(email.raw_email);
        });
        actions.appendChild(button);
        if (href) {
          actions.appendChild(openHtmlLink("btn-default btn-small", href));
        }
      }
    }

    function renderTabs(body, email) {
      var n = ++guid;
      var panelId = "incoming-email-panel-" + n;
      var tabs = [
        { key: "raw", prefix: "post.raw_email.displays.raw" },
        email.text_part ? { key: "text_part", prefix: "post.raw_email.displays.text_part" } : null,
        email.html_part ? { key: "html_part", prefix: "post.raw_email.displays.html_part" } : null,
      ].filter(Boolean);

      var root = document.createElement("div");
      root.className = "d-tabs incoming-email-modal__tabs";
      root.innerHTML =
        '<div class="incoming-email-modal__toolbar">' +
        '<div class="d-overflow-controls --owned-scroller d-tabs__strip-controls">' +
        '<div class="d-tabs__tablist" role="tablist"></div></div>' +
        '<div class="incoming-email-modal__actions"></div></div>' +
        '<div class="d-tabs__panel" role="tabpanel" tabindex="0"></div>';
      var toolbar = root.querySelector(".incoming-email-modal__toolbar");
      var tablist = root.querySelector(".d-tabs__tablist");
      tablist.setAttribute("aria-label", t("raw_email.formats"));
      var actions = root.querySelector(".incoming-email-modal__actions");
      var panel = root.querySelector(".d-tabs__panel");
      panel.id = panelId;

      tabs.forEach(function (tab) {
        var button = document.createElement("button");
        button.className = "d-tabs__tab";
        button.title = t(tab.prefix + ".title");
        button.setAttribute("aria-controls", panelId);
        button.dataset.dTab = tab.key;
        button.id = "incoming-email-tab-" + n + "-" + tab.key;
        button.setAttribute("role", "tab");
        button.type = "button";
        button.textContent = t(tab.prefix + ".button");
        tablist.appendChild(button);
      });

      function activate(key) {
        state.tab = key;
        tablist.querySelectorAll("[role='tab']").forEach(function (button) {
          var active = button.dataset.dTab === key;
          button.setAttribute("aria-selected", active ? "true" : "false");
          // dRovingFocus: the selected tab is the tablist's one tab stop.
          button.tabIndex = active ? 0 : -1;
          if (active) {
            panel.setAttribute("aria-labelledby", button.id);
          }
        });
        var tab = tabs.find(function (x) {
          return x.key === key;
        });
        panel.textContent = "";
        if (key === "html_part") {
          var frame = document.createElement("iframe");
          frame.className = "incoming-email-html-part";
          frame.setAttribute("sandbox", "");
          frame.src = previewUrl();
          frame.title = t(tab.prefix + ".title");
          panel.appendChild(frame);
        } else {
          panel.appendChild(emailSource(t(tab.prefix + ".title"), key === "raw" ? email.raw_email : email.text_part));
        }
        renderActions(actions, email);
      }

      tablist.addEventListener("click", function (event) {
        var button = event.target.closest("[role='tab']");
        if (button && button.dataset.dTab !== state.tab) {
          activate(button.dataset.dTab);
        }
      });
      // dRovingFocus: the arrow keys, Home and End move between the tabs
      // (wrapping), activating the one they land on.
      tablist.addEventListener("keydown", function (event) {
        var buttons = Array.prototype.slice.call(tablist.querySelectorAll("[role='tab']"));
        var index = buttons.indexOf(document.activeElement);
        if (index === -1) {
          return;
        }
        var next = null;
        if (event.key === "ArrowRight") {
          next = buttons[(index + 1) % buttons.length];
        } else if (event.key === "ArrowLeft") {
          next = buttons[(index - 1 + buttons.length) % buttons.length];
        } else if (event.key === "Home") {
          next = buttons[0];
        } else if (event.key === "End") {
          next = buttons[buttons.length - 1];
        }
        if (next) {
          event.preventDefault();
          next.focus();
          if (next.dataset.dTab !== state.tab) {
            activate(next.dataset.dTab);
          }
        }
      });
      actions.addEventListener("focusin", function (event) {
        var action = event.target.dataset && event.target.dataset.emailAction;
        if (action) {
          state.lastFocusedAction = action;
        }
      });
      // The menu's items live in the modal's float outlet.
      if (modalEl) {
        modalEl.querySelector(".d-modal__float-outlet").addEventListener("focusin", function (event) {
          var action = event.target.closest && event.target.closest("[data-email-action]");
          if (action) {
            state.lastFocusedAction = action.dataset.emailAction;
          }
        });
      }

      // resizeToolbar (dOnResize): narrower than 36rem, the actions are
      // compact; focus in them follows to the layout's counterpart.
      if (window.ResizeObserver) {
        observer = new ResizeObserver(function (entries) {
          var width = entries[entries.length - 1].contentRect.width;
          var rem = parseFloat(getComputedStyle(document.documentElement).fontSize) || 16;
          var compact = width < 36 * rem;
          if (compact === state.compact) {
            return;
          }
          var hadFocus =
            actions.contains(document.activeElement) ||
            Boolean(state.menu && state.menu.content && state.menu.content.contains(document.activeElement));
          state.compact = compact;
          renderActions(actions, email);
          if (previewUrl() && hadFocus) {
            var selector = compact ? "[data-trigger]" : '[data-email-action="' + state.lastFocusedAction + '"]';
            var target = actions.querySelector(selector);
            if (target) {
              target.focus();
            }
          }
        });
        observer.observe(toolbar);
      }

      body.textContent = "";
      body.appendChild(root);
      activate(state.tab);
    }

    function renderEmail(body, email) {
      if (!email || !email.raw_email) {
        body.textContent = t("raw_email.not_available");
        return;
      }
      renderTabs(body, email);
    }

    Discourse.modal.show({
      className: "incoming-email-modal",
      title: t("raw_email.title"),
      bodyClass: "incoming-email-modal__body",
      autofocus: "close",
      onClose: function () {
        closeMenu();
        if (observer) {
          observer.disconnect();
        }
      },
      body: function (body) {
        modalEl = body.closest(".d-modal");
        // DAsyncContent: loading, then the email, its absence, or the error.
        if (!id) {
          renderEmail(body, { raw_email: model.rawEmail });
          return;
        }
        body.innerHTML = '<span role="status"></span>';
        setText(body, "[role='status']", t("loading"));
        loadRawEmail(id).then(
          function (email) {
            renderEmail(body, email);
          },
          function (error) {
            body.innerHTML = '<div class="alert alert-error" role="alert"></div>';
            setText(body, "[role='alert']", error.message);
          }
        );
      },
    });
  }

  Discourse.rawEmail = { show: show };

  // PostMetaDataEmailIndicator's button: the post's incoming email.
  document.addEventListener("click", function (event) {
    var button = event.target.closest && event.target.closest(".topic-meta-data .post-info.raw-email");
    if (!button) {
      return;
    }
    var article = button.closest("article[data-post-id]");
    if (article) {
      event.preventDefault();
      show({ id: article.dataset.postId });
    }
  });
})();
