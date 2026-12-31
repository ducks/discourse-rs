// discourse-ai's card for a tool its bot waits to use (initializers/
// ai-tool-approval.gjs and components/ai-tool-approval.gjs), drawn in the
// `div[data-ai-tool-approval-reviewable-id]` of the bot's post: what it
// asks for, and for staff the buttons that settle it. Strings, and whether
// the viewer is staff, in #ai-tool-approval-config
// (src/plugins/ai/ai_bot/view.rs).
(function () {
  "use strict";

  if (!Discourse.once("ai-tool-approval")) {
    return;
  }

  var PENDING = 0;
  var APPROVED = 1;
  // By reviewable: a reply being written is drawn anew every half a second,
  // and its cards come back as they were.
  var known = {};

  function config() {
    var script = document.getElementById("ai-tool-approval-config");
    return script ? JSON.parse(script.textContent) : { strings: {} };
  }

  function basePath() {
    var meta = document.querySelector('meta[name="discourse-base-uri"]');
    return meta ? meta.content : "";
  }

  function request(path, options) {
    var headers = {};
    try {
      headers = JSON.parse(document.body.getAttribute("hx-headers") || "{}");
    } catch (e) {
      // No token: the server refuses the request and says so.
    }
    headers["X-Requested-With"] = "XMLHttpRequest";
    headers.Accept = "application/json";
    return fetch(basePath() + path, Object.assign({ credentials: "same-origin", headers: headers }, options)).then(
      function (response) {
        return response
          .json()
          .catch(function () {
            return {};
          })
          .then(function (body) {
            if (!response.ok) {
              var error = new Error((body.errors || [response.statusText || response.status]).join("\n"));
              error.status = response.status;
              throw error;
            }
            return body;
          });
      }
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

  function el(tag, className, children) {
    var node = document.createElement(tag);
    if (className) {
      node.className = className;
    }
    [].concat(children === undefined ? [] : children).forEach(function (child) {
      node.append(child);
    });
    return node;
  }

  function icon(name, extra) {
    var holder = document.createElement("template");
    holder.innerHTML =
      '<svg class="fa d-icon d-icon-' +
      name +
      " svg-icon fa-width-auto " +
      (extra || "") +
      ' svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#' +
      name +
      '"></use></svg>';
    return holder.content.firstChild;
  }

  function text(value) {
    return typeof value === "object" ? JSON.stringify(value) : String(value);
  }

  // actionLabel
  function title(reviewable) {
    var name = (reviewable.tool_name || "").replaceAll("_", " ");
    return name.charAt(0).toUpperCase() + name.slice(1);
  }

  // ApprovalDetails
  function summary(reviewable, strings) {
    var parameters = reviewable.tool_parameters;
    if (!parameters || typeof parameters !== "object") {
      parameters = {};
    }
    var rows = [[strings.agent, (reviewable.payload || {}).agent_name || ""]];
    if (parameters.username) {
      rows.push([strings.user, "@" + parameters.username]);
    }
    Object.keys(parameters).forEach(function (key) {
      if (key !== "username") {
        rows.push([key, text(parameters[key])]);
      }
    });
    var out = el("div", "ai-tool-approval__summary");
    rows.forEach(function (row) {
      out.append(el("span", "ai-tool-approval__label", row[0]), el("span", "ai-tool-approval__value", row[1]));
    });
    return out;
  }

  function button(className, name, label, action) {
    var node = el("button", "btn btn-icon-text " + className, [icon(name), el("span", "d-button-label", label)]);
    node.type = "button";
    node.addEventListener("click", action);
    return node;
  }

  function perform(card, state, actionId) {
    var article = card.closest("article[data-post-id]");
    if (state.performing || !article) {
      return;
    }
    state.performing = true;
    draw(card, state);
    var data = new URLSearchParams({ post_id: article.dataset.postId, version: state.reviewable.version });
    request("/review/" + state.id + "/perform/" + actionId, { method: "PUT", body: data })
      .then(function () {
        state.reviewable = Object.assign({}, state.reviewable, { status: actionId === "approve" ? APPROVED : 2 });
      }, showError)
      .then(function () {
        state.performing = false;
        redraw(state);
      });
  }

  function draw(card, state) {
    var cfg = config();
    var strings = cfg.strings;
    var reviewable = state.reviewable;
    var status = function (label) {
      return el("span", "ai-tool-approval__status", label);
    };
    card.classList.remove("--resolved");
    if (!reviewable) {
      card.replaceChildren(status(state.problem ? strings[state.problem] : strings.loading));
      return;
    }
    if (reviewable.status !== PENDING) {
      var approved = reviewable.status === APPROVED;
      var badge = el("span", "ai-tool-approval__badge " + (approved ? "--approved" : "--rejected"), [
        icon(approved ? "check" : "xmark"),
        approved ? strings.approved : reviewable.status === 2 ? strings.rejected : "",
      ]);
      var details = el("details", "ai-tool-approval__details ai-details", [
        el("summary", "ai-tool-approval__toggle ai-details__summary", [
          icon("chevron-right", "ai-details__caret --collapsed"),
          icon("chevron-down", "ai-details__caret --expanded"),
          el("span", "ai-tool-approval__title", title(reviewable)),
          badge,
        ]),
        summary(reviewable, strings),
      ]);
      details.open = Boolean(state.open);
      details.addEventListener("toggle", function () {
        // One taken off the page closes nothing.
        if (details.isConnected) {
          state.open = details.open;
        }
      });
      card.classList.add("--resolved");
      card.replaceChildren(details);
      return;
    }
    var last = status(strings.awaiting_staff);
    if (cfg.staff) {
      last = el("div", "ai-tool-approval__actions", [
        button("btn-danger", "xmark", strings.reject, function () {
          perform(card, state, "reject");
        }),
        button("btn-primary", "check", strings.approve, function () {
          perform(card, state, "approve");
        }),
      ]);
      last.querySelectorAll("button").forEach(function (node) {
        node.disabled = Boolean(state.performing);
      });
    }
    card.replaceChildren(
      el("div", "ai-tool-approval__title --pending", title(reviewable)),
      summary(reviewable, strings),
      last
    );
  }

  function redraw(state) {
    document.querySelectorAll('.ai-tool-approval[data-reviewable-id="' + state.id + '"]').forEach(function (card) {
      draw(card, state);
    });
  }

  function load(state) {
    if (state.loading) {
      return;
    }
    state.loading = true;
    request("/review/" + state.id)
      .then(
        function (body) {
          // What was decided here meanwhile is newer.
          if (!state.performing && !(state.reviewable && state.reviewable.status !== PENDING)) {
            state.reviewable = body.reviewable;
          }
        },
        function (error) {
          // Those who may not see the queue are told what they would be.
          state.problem = error.status === 403 || error.status === 404 ? "awaiting_staff" : "load_error";
        }
      )
      .then(function () {
        state.loading = false;
        if (!state.performing) {
          redraw(state);
        }
      });
  }

  function mount(el_, postId) {
    var id = el_.getAttribute("data-ai-tool-approval-reviewable-id");
    if (!/^\d+$/.test(id) || el_.querySelector(":scope > .ai-tool-approval")) {
      return;
    }
    var state = known[id] || (known[id] = { id: id });
    // The same one on another page, or after a while, may have been settled.
    if (state.postId !== postId) {
      state = known[id] = { id: id, postId: postId };
    }
    var card = el("div", "ai-tool-approval");
    card.dataset.reviewableId = id;
    draw(card, state);
    el_.replaceChildren(card);
    if ((!state.reviewable || state.reviewable.status === PENDING) && !state.problem) {
      load(state);
    }
  }

  // Anyone may write the markup: only a bot's or the system's post, whose
  // author has no positive id, has the card.
  Discourse.decorateCooked("ai-tool-approval", function (cooked) {
    var article = cooked.closest("article[data-post-id]");
    if (!article || !(Number(article.dataset.userId) <= 0)) {
      return;
    }
    cooked.querySelectorAll("div[data-ai-tool-approval-reviewable-id]").forEach(function (node) {
      mount(node, article.dataset.postId);
    });
  });

  document.addEventListener("htmx:afterSettle", function (event) {
    if (event.detail && event.detail.boosted) {
      known = {};
    }
  });
})();
