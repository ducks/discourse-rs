// Sharing a conversation with discourse-ai's bot. The share button on a
// reply (components/post-menu/ai-share-button.gjs) copies the first
// exchanges at once, and further on asks how many of the last ones
// (components/modal/share-modal.gjs, lib/copy-conversation.js);
// Discourse.aiShare.conversation(topicId) shares the whole of it publicly
// (lib/ai-bot-helper.js showShareConversationModal, components/modal/
// share-full-topic-modal.gjs), as the menu in ai-conversations.js does; and
// a member's activity lists what they shared (components/
// shared-conversations-list.gjs). Strings in .ai-share-config
// (src/plugins/ai/ai_bot/sharing.rs).
(function () {
  "use strict";

  if (!Discourse.once("ai-share")) {
    return;
  }

  var SHARES = "/discourse-ai/ai-bot/shared-ai-conversations";
  var AUTO_COPY_THRESHOLD = 4;
  // lib/post-action-feedback.js
  var FEEDBACK_MS = 2500;
  var JUST_COPIED_MS = 2000;

  function config() {
    return JSON.parse(document.querySelector(".ai-share-config").textContent);
  }

  function str(name) {
    return config().strings[name] || name;
  }

  function basePath() {
    var meta = document.querySelector('meta[name="discourse-base-uri"]');
    return meta ? meta.content : "";
  }

  function absoluteUrl(path) {
    return new URL(path, window.location.origin).href;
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

  function button(className, iconName, label, action) {
    var out = el("button", "btn btn-icon-text " + className);
    out.type = "button";
    out.innerHTML = Discourse.cooked.icon(iconName);
    out.append(el("span", "d-button-label", label));
    out.addEventListener("click", action);
    return out;
  }

  // popupAjaxError
  function showError(error) {
    Discourse.dialog.popupAjaxError(String((error && error.message) || error));
  }

  function ajax(method, path, form) {
    var headers = {};
    try {
      headers = JSON.parse(document.body.getAttribute("hx-headers") || "{}");
    } catch (e) {
      // No token: the server refuses the request and says so.
    }
    headers["X-Requested-With"] = "XMLHttpRequest";
    headers.Accept = "application/json";
    var options = { method: method, credentials: "same-origin", headers: headers };
    if (form) {
      headers["Content-Type"] = "application/x-www-form-urlencoded";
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
            throw new Error(((body && body.errors) || [response.statusText || response.status]).join("\n"));
          }
          return body;
        });
    });
  }

  // clipboardCopyAsync: `text` is a function, called at once, as a browser
  // takes a copy only from the click that asked for it.
  function copyAsync(text) {
    if (!navigator.clipboard) {
      return Promise.reject(new DOMException("The request is not allowed", "NotAllowedError"));
    }
    if (!window.ClipboardItem) {
      return text().then(function (value) {
        return navigator.clipboard.writeText(value);
      });
    }
    // The clipboard's own error would hide why there was nothing to copy.
    var failure = null;
    var blob = text().then(
      function (value) {
        return new Blob([value], { type: "text/plain" });
      },
      function (error) {
        failure = error;
        throw error;
      }
    );
    return navigator.clipboard.write([new window.ClipboardItem({ "text/plain": blob })]).catch(function (error) {
      throw failure || error;
    });
  }

  // toasts.success({ duration: "short" })
  function toast(text) {
    var section = document.querySelector("section.fk-d-toasts");
    if (!section) {
      section = el("section", "fk-d-toasts");
      document.body.appendChild(section);
    }
    var output = el("output", "fk-d-toast");
    output.setAttribute("role", "status");
    output.innerHTML =
      '<div class="fk-d-default-toast -success"><div class="fk-d-default-toast__icon-container">' +
      Discourse.cooked.icon("check") +
      '</div><div class="fk-d-default-toast__main-container"><div class="fk-d-default-toast__texts"><div class="fk-d-default-toast__message"></div></div></div><div class="fk-d-default-toast__close-container"><button class="btn no-text btn-icon btn-transparent" type="button">' +
      Discourse.cooked.icon("xmark") +
      '<span aria-hidden="true">&#8203;</span></button></div></div>';
    output.querySelector(".fk-d-default-toast__message").textContent = text;
    section.appendChild(output);
    var close = function () {
      output.remove();
    };
    output.querySelector("button").addEventListener("click", close);
    setTimeout(close, 3000);
  }

  // A post by its author's name, as both dialogs show it.
  function contextHtml(username, cooked) {
    var preview = new DOMParser().parseFromString(cooked, "text/html");
    preview.querySelectorAll(".ai-artifact-controls, .copy-embed").forEach(function (control) {
      control.remove();
    });
    return [el("p", "", el("b", "", username + ":"))].concat(Array.from(preview.body.childNodes));
  }

  // --- some of the conversation, copied ------------------------------------

  // The posts on the page up to that one: { id, number }.
  function loadedPosts(upTo) {
    return Array.from(document.querySelectorAll("#posts > [data-post-number] > article[data-post-id]"))
      .map(function (article) {
        return { id: article.dataset.postId, number: Number(article.parentElement.dataset.postNumber) };
      })
      .filter(function (post) {
        return post.number <= upTo;
      });
  }

  function fetchPosts(topicId, posts) {
    var params = new URLSearchParams();
    posts.forEach(function (post) {
      params.append("post_ids[]", post.id);
    });
    params.set("include_raw", "true");
    return ajax("GET", "/t/" + topicId + "/posts.json?" + params.toString()).then(function (body) {
      return body.post_stream.posts;
    });
  }

  // generateClipboard
  function quote(title, posts) {
    var lines = [
      "<details class='ai-quote' data-ai-generated='true'>",
      "<summary>",
      "<span>" + title + "</span>",
      "<span title='" + str("ai_bot.ai_title") + "'>" + str("ai_bot.ai_label") + "</span>",
      "</summary>",
    ];
    posts.forEach(function (post) {
      lines.push("", "**" + post.username + ":**", "", post.raw);
    });
    lines.push("</details>");
    return lines.join("\n");
  }

  function copyConversation(topic, posts) {
    return copyAsync(function () {
      return fetchPosts(topic.id, posts).then(function (loaded) {
        return quote(topic.title, loaded);
      });
    });
  }

  // showFeedback
  function showFeedback(target, postId) {
    var alert = el("div", "post-action-feedback-alert -success", str("ai_bot.conversation_shared"));
    var holder = el("template");
    holder.innerHTML =
      '<svg class="post-action-menu__share-ai-checkmark post-action-feedback-svg is-visible" id="svg_post-action-menu__share-ai_' +
      postId +
      '" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 52 52"><path class="checkmark__check" fill="none" d="M13 26 l10 10 20 -20"/></svg>';
    var checkmark = holder.content.firstChild;
    target.append(alert, checkmark);
    target.classList.add("post-action-feedback-button", "--activated", "--transition");
    setTimeout(function () {
      target.classList.remove("--activated");
    }, FEEDBACK_MS - 250);
    setTimeout(function () {
      target.classList.remove("--transition");
      alert.remove();
      checkmark.remove();
    }, FEEDBACK_MS);
  }

  function shareModal(topic, posts) {
    fetchPosts(topic.id, posts).then(function (loaded) {
      var preview = null;
      // How many exchanges, a question with its answer.
      var count = 1;

      function draw() {
        preview.replaceChildren();
        loaded.slice(-count * 2).forEach(function (post) {
          preview.append.apply(preview, contextHtml(post.username, post.cooked));
        });
      }

      var close = Discourse.modal.show({
        className: "ai-share-modal",
        title: str("ai_bot.share_modal.title"),
        body: function (body) {
          preview = el("div", "ai-share-modal__preview");
          body.append(preview);
          draw();
        },
        footer: function (footer) {
          var range = el("input", "ember-text-field");
          range.type = "range";
          range.min = "1";
          range.max = String(loaded.length / 2);
          range.value = "1";
          range.setAttribute("aria-label", str("ai_bot.share_modal.context"));
          var shown = el("span", "", "1");
          range.addEventListener("input", function () {
            count = Number(range.value);
            shown.textContent = range.value;
          });
          range.addEventListener("change", draw);
          var copied = el("span", "ai-share-modal__just-copied");
          footer.append(
            el("div", "ai-share-modal__slider", [
              range,
              el("div", "ai-share-modal__context", [str("ai_bot.share_modal.context") + " ", shown]),
            ]),
            button("btn-primary confirm", "copy", str("ai_bot.share_modal.copy"), function () {
              copyConversation(topic, posts.slice(-count * 2)).then(function () {
                copied.textContent = str("ai_bot.conversation_shared");
                setTimeout(function () {
                  copied.textContent = "";
                }, JUST_COPIED_MS);
              }, showError);
            }),
            copied
          );
          if (config().may_share) {
            var link = el("a", "", el("span", "ai-share-modal__share-tip", str("ai_bot.share_modal.share_tip")));
            link.href = "";
            link.addEventListener("click", function (event) {
              event.preventDefault();
              event.stopPropagation();
              close();
              conversation(topic.id);
            });
            footer.append(link);
          }
        },
      });
    }, showError);
  }

  document.addEventListener("click", function (event) {
    var target = event.target.closest(".post-action-menu__share-ai");
    var article = target && target.closest("article[data-post-id]");
    if (!article) {
      return;
    }
    var topic = JSON.parse(document.getElementById("quote-button-config").textContent).topic;
    var number = Number(article.parentElement.dataset.postNumber);
    var posts = loadedPosts(number);
    if (number > AUTO_COPY_THRESHOLD) {
      shareModal(topic, posts);
      return;
    }
    copyConversation(topic, posts).then(function () {
      showFeedback(target, article.dataset.postId);
    }, showError);
  });

  // --- the whole of it, shared publicly ------------------------------------

  function confirmRevoke(didConfirm, didCancel) {
    Discourse.dialog.confirm({
      title: str("ai_artifact.confirm_revoke_conversation_title"),
      message: str("ai_artifact.confirm_revoke_conversation_message"),
      confirmLabel: str("ai_artifact.revoke_conversation"),
      confirmClass: "btn-danger",
      didConfirm: didConfirm,
      didCancel: didCancel,
    });
  }

  function revokeShare(key) {
    return ajax("DELETE", SHARES + "/" + encodeURIComponent(key) + ".json");
  }

  function fullTopicModal(model) {
    var key = model.share_key;
    // Sharing, deleting or asking whether to.
    var busy = false;
    var footer = null;

    function draw() {
      var share = button(
        "btn-primary confirm",
        "copy",
        str("ai_bot.share_full_topic_modal." + (key ? "update" : "share")),
        function () {
          set(true);
          copyAsync(function () {
            return ajax("POST", SHARES, { topic_id: model.topic_id }).then(function (body) {
              key = body.share_key;
              return absoluteUrl(basePath() + SHARES + "/" + key);
            });
          })
            .then(function () {
              toast(str("ai_bot.conversation_shared"));
            }, showError)
            .then(function () {
              set(false);
            });
        }
      );
      share.disabled = busy;
      footer.replaceChildren(share);
      if (key) {
        var remove = button("btn-danger", "far-trash-can", str("ai_bot.share_full_topic_modal.delete"), function () {
          set(true);
          confirmRevoke(
            function () {
              revokeShare(key)
                .then(function () {
                  key = null;
                }, showError)
                .then(function () {
                  set(false);
                });
            },
            function () {
              set(false);
            }
          );
        });
        remove.disabled = busy;
        footer.append(remove);
      }
    }

    function set(value) {
      busy = value;
      draw();
    }

    Discourse.modal.show({
      className: "ai-share-full-topic-modal",
      title: str("ai_bot.share_full_topic_modal.title"),
      body: function (body) {
        var context = el("div", "ai-share-full-topic-modal__body");
        model.context.forEach(function (post) {
          context.append.apply(context, contextHtml(post.username, post.cooked));
        });
        body.append(context);
      },
      footer: function (element) {
        footer = element;
        draw();
      },
    });
  }

  function conversation(topicId) {
    return ajax("GET", SHARES + "/preview/" + topicId + ".json").then(fullTopicModal, showError);
  }

  Discourse.aiShare = {
    // can_share_ai_bot_conversations: this script outlives the page that
    // brought it, and comes with the copy button too, so the page says.
    allowed: function () {
      return Boolean(document.querySelector(".ai-share-config")) && config().may_share;
    },
    conversation: conversation,
  };

  // --- what a member shared ------------------------------------------------

  function sharedList(root, data) {
    var items = data.items;
    var hasMore = data.has_more;
    var cursor = data.next_cursor;
    var canManage = data.can_manage === true;
    var order = "newest";
    var loading = false;
    var failed = false;
    var confirming = false;
    var observer = null;

    function fetchPage(wanted, after) {
      var params = new URLSearchParams({ user_id: data.user_id, order: wanted });
      if (after) {
        params.set("cursor", JSON.stringify(after));
      }
      return ajax("GET", SHARES + ".json?" + params.toString());
    }

    function done() {
      loading = false;
      draw();
    }

    function toggleSort() {
      var wanted = order === "newest" ? "oldest" : "newest";
      loading = true;
      draw();
      fetchPage(wanted)
        .then(function (page) {
          order = wanted;
          items = page.items;
          hasMore = page.has_more;
          cursor = page.next_cursor;
          failed = false;
        })
        .catch(showError)
        .then(done);
    }

    function loadMore() {
      if (loading || confirming || failed || !hasMore) {
        return;
      }
      loading = true;
      draw();
      fetchPage(order, cursor)
        .then(
          function (page) {
            items = items.concat(page.items);
            hasMore = page.has_more;
            cursor = page.next_cursor;
          },
          function () {
            failed = true;
          }
        )
        .then(done);
    }

    function revoke(item) {
      confirming = true;
      draw();
      confirmRevoke(
        function () {
          confirming = false;
          loading = true;
          draw();
          revokeShare(item.share_key)
            .then(function () {
              items = items.filter(function (other) {
                return other !== item;
              });
            })
            .catch(showError)
            .then(done);
        },
        function () {
          confirming = false;
          draw();
        }
      );
    }

    function card(item) {
      var title = item.title;
      if (item.available) {
        title = el("a", "", item.title);
        title.href = item.url;
        title.rel = "noopener noreferrer";
        title.target = "_blank";
      }
      var details = el("div", "shared-conversations__details", el("h3", "", title));
      if (item.created_at) {
        var date = Discourse.dates.shortDate(new Date(item.created_at).getTime());
        details.append(el("div", "shared-conversations__meta", el("small", "", date)));
      }
      if (!item.available) {
        details.append(el("p", "shared-conversations__unavailable", str("shared_ai_conversations.unavailable")));
      }
      var out = el("li", "shared-conversations__card", details);
      if (canManage) {
        var actions = el("div", "shared-conversations__actions");
        if (item.available) {
          actions.append(
            button("btn-default shared-conversations__copy-link", "link", str("ai_artifact.copy_link"), function () {
              copyAsync(function () {
                return Promise.resolve(absoluteUrl(item.url));
              }).then(function () {
                toast(str("ai_artifact.copied"));
              }, showError);
            })
          );
        }
        actions.append(
          button(
            "btn-danger shared-conversations__revoke",
            "far-trash-can",
            str("ai_artifact.revoke_conversation"),
            function () {
              revoke(item);
            }
          )
        );
        out.append(actions);
      }
      return out;
    }

    function draw() {
      if (!root.isConnected) {
        return;
      }
      var heading = el("h2", "", str("shared_ai_conversations.title"));
      heading.id = "shared-conversations-heading";
      var list = el("ol", "shared-conversations__list", items.map(card));
      if (!items.length && !hasMore) {
        list.append(el("li", "shared-conversations__empty", str("shared_ai_conversations.empty")));
      }
      root.replaceChildren(
        heading,
        el(
          "div",
          "shared-conversations__controls",
          button(
            "btn-flat shared-conversations__sort",
            "chevron-down",
            str("ai_artifact." + order + "_first"),
            toggleSort
          )
        ),
        list
      );
      root.querySelectorAll("button").forEach(function (b) {
        b.disabled = loading || confirming;
      });
      if (observer) {
        observer.disconnect();
        observer = null;
      }
      if (loading) {
        root.append(el("div", "shared-conversations__loading", el("div", "spinner")));
      } else if (failed) {
        var retry = el(
          "button",
          "btn btn-text shared-conversations__retry",
          el("span", "d-button-label", str("ai_artifact.retry_loading"))
        );
        retry.type = "button";
        retry.addEventListener("click", function () {
          failed = false;
          loadMore();
        });
        root.append(retry);
      } else if (hasMore && !confirming) {
        // DLoadMore
        var sentinel = el("div", "load-more-sentinel");
        sentinel.setAttribute("aria-hidden", "true");
        root.append(sentinel);
        observer = new IntersectionObserver(function (entries) {
          if (
            entries.some(function (entry) {
              return entry.isIntersecting;
            })
          ) {
            loadMore();
          }
        });
        observer.observe(sentinel);
      }
    }

    draw();
    return function () {
      if (observer) {
        observer.disconnect();
      }
    };
  }

  Discourse.onPage(function () {
    var data = document.getElementById("shared-conversations-data");
    var root = document.querySelector(".shared-conversations");
    if (data && root) {
      return sharedList(root, JSON.parse(data.textContent));
    }
  });
})();
