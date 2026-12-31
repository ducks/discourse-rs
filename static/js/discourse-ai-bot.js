// discourse-ai's bot on the topic page (initializers/ai-bot-replies.js): a
// reply shown as it is written, from the page's stream's `ai-bot` events
// (GET /live, which cooks what the model wrote so far), its Stop and Retry
// buttons, and the look of its thinking (decorate-ai-thinking.js). Ember
// types the new letters out between updates; here they land together. Its
// app events bot-reply-started and bot-reply-finished are ai-bot:started
// and ai-bot:finished, for ai-docked-composer.js.
(function () {
  "use strict";

  if (!Discourse.once("discourse-ai-bot")) {
    return;
  }

  // GIVE_UP_INTERVAL
  var GIVE_UP_MS = 600000;
  var timers = {};

  function basePath() {
    var meta = document.querySelector('meta[name="discourse-base-uri"]');
    return meta ? meta.content : "";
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

  // popupAjaxError
  function showError(message) {
    if (Discourse.dialog) {
      Discourse.dialog.alert(message);
    } else {
      window.alert(message);
    }
  }

  function send(article, what) {
    var id = article.dataset.postId;
    return fetch(basePath() + "/discourse-ai/ai-bot/post/" + id + "/" + what, {
      method: "POST",
      credentials: "same-origin",
      headers: csrfHeaders(),
    }).then(
      function (response) {
        if (response.ok) {
          return true;
        }
        return response
          .json()
          .catch(function () {
            return {};
          })
          .then(function (body) {
            showError((body.errors || [response.statusText]).join("\n"));
            return false;
          });
      },
      function (error) {
        showError(String(error.message || error));
        return false;
      }
    );
  }

  function announce(name, postId) {
    document.dispatchEvent(new CustomEvent("ai-bot:" + name, { detail: { postId: Number(postId) } }));
  }

  function finish(article) {
    clearTimeout(timers[article.dataset.postId]);
    delete timers[article.dataset.postId];
    article.classList.remove("streaming");
    article.querySelectorAll(".cooked .progress-dot").forEach(function (dot) {
      dot.remove();
    });
    announce("finished", article.dataset.postId);
  }

  document.addEventListener("click", function (event) {
    var button = event.target.closest(".ai-cancel-streaming, .cancel-streaming, .ai-retry-streaming");
    var article = button && button.closest("article[data-post-id]");
    if (!article || button.disabled) {
      return;
    }
    var retry = button.classList.contains("ai-retry-streaming");
    button.disabled = true;
    send(article, retry ? "retry" : "stop-streaming").then(function (ok) {
      button.disabled = false;
      if (ok && !retry) {
        finish(article);
      }
    });
  });

  function blankText(node) {
    return node.nodeType === Node.TEXT_NODE && !/\S/.test(node.textContent);
  }

  // addProgressDecoration: the dot at the end of the last block.
  function addDot(content) {
    var block = content;
    for (;;) {
      var last = block.lastChild;
      while (last && blankText(last)) {
        last = last.previousSibling;
      }
      if (!last || last.nodeType !== Node.ELEMENT_NODE) {
        break;
      }
      block = last;
    }
    var dot = document.createElement("span");
    dot.className = "progress-dot";
    block.appendChild(dot);
  }

  function show(data) {
    var article = document.querySelector('article[data-post-id="' + Number(data.post_id) + '"]');
    var cooked = article && article.querySelector(".cooked");
    // Its post may be on its way still.
    if (!cooked) {
      announce(data.done ? "finished" : "started", data.post_id);
      return;
    }
    // The sections a reader opened stay open (a tool's card sees to its own).
    var open = Array.prototype.map.call(cooked.querySelectorAll("details:not(.ai-tool-approval__details)"), function (el) {
      return el.open;
    });
    var barrier = cooked.querySelector(":scope > .cooked-selection-barrier");
    var fresh = document.createElement("div");
    fresh.className = "cooked";
    fresh.innerHTML = data.cooked || "";
    fresh.querySelectorAll("details").forEach(function (el, i) {
      if (open[i]) {
        el.open = true;
      }
    });
    if (!data.done) {
      addDot(fresh);
    }
    if (barrier) {
      fresh.appendChild(barrier);
    }
    cooked.replaceWith(fresh);
    if (Discourse.decorateCooked) {
      Discourse.decorateCooked.apply(fresh);
    }
    if (data.done) {
      finish(article);
      return;
    }
    article.classList.add("streaming");
    announce("started", data.post_id);
    clearTimeout(timers[data.post_id]);
    timers[data.post_id] = setTimeout(function () {
      finish(article);
    }, GIVE_UP_MS);
  }

  document.addEventListener("htmx:sseBeforeMessage", function (event) {
    var message = event.detail;
    if (!message || message.type !== "ai-bot") {
      return;
    }
    event.preventDefault();
    try {
      show(JSON.parse(message.data));
    } catch (e) {
      window.console && console.error("ai-bot", e);
    }
  });

  // The topic map's Participants open their cards, as the header's do
  // (static/js/header-topic-info.js).
  document.addEventListener(
    "click",
    function (event) {
      var link = event.target.closest(".ai-conversation__participants a.icon");
      if (!link || event.button || event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) {
        return;
      }
      var group = link.parentNode.classList.contains("trigger-group-card");
      var card = group ? Discourse.showGroupCard : Discourse.showUserCard;
      if (!card) {
        return;
      }
      event.preventDefault();
      event.stopImmediatePropagation();
      card(link.getAttribute("title"), link);
    },
    true
  );

  function caret(name, state) {
    return (
      '<svg class="fa d-icon d-icon-' +
      name +
      " svg-icon fa-width-auto ai-details__caret --" +
      state +
      ' svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#' +
      name +
      '"></use></svg>'
    );
  }

  if (Discourse.decorateCooked) {
    Discourse.decorateCooked("ai-thinking", function (el) {
      el.querySelectorAll("details.ai-thinking > summary").forEach(function (summary) {
        summary.parentElement.classList.add("ai-details");
        summary.classList.add("ai-details__summary");
        if (!summary.querySelector(":scope > .ai-details__caret")) {
          summary.insertAdjacentHTML(
            "afterbegin",
            caret("chevron-right", "collapsed") + caret("chevron-down", "expanded")
          );
        }
      });
    });
  }
})();
