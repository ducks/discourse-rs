// discourse-ai's debug button on a bot's reply (components/post-menu/
// ai-debug-button.gjs) and what it opens (components/modal/
// debug-ai-modal.gjs, with ai-decoded-transcript.gjs, ai-payload-viewer.gjs
// and lib/decoded-response.js): the request that wrote the reply, the
// model's answer, and what they took. Strings in #ai-debug-modal-strings
// (src/plugins/ai/ai_bot/docked.rs).
(function () {
  "use strict";

  if (!Discourse.once("ai-debug-modal")) {
    return;
  }

  var JSON_FORMAT_LIMIT = 200000;
  // DCopyButton's
  var COPIED_MS = 3000;

  function basePath() {
    var meta = document.querySelector('meta[name="discourse-base-uri"]');
    return meta ? meta.content : "";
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

  function showError(error) {
    var message = String((error && error.message) || error);
    if (Discourse.dialog) {
      Discourse.dialog.alert(message);
    } else {
      window.alert(message);
    }
  }

  function getJson(path) {
    return fetch(basePath() + path, {
      credentials: "same-origin",
      headers: { Accept: "application/json", "X-Requested-With": "XMLHttpRequest" },
    }).then(function (response) {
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

  // lib/decoded-response.js

  function isObject(value) {
    return Boolean(value) && typeof value === "object" && !Array.isArray(value);
  }

  function validToolCall(call) {
    return isObject(call) && typeof call.name === "string" && "arguments" in call;
  }

  function validToolResult(result) {
    return isObject(result) && "result" in result;
  }

  function filled(value) {
    return typeof value === "string" && value.length > 0;
  }

  function isDecoded(value) {
    return (
      isObject(value) &&
      (filled(value.thinking) ||
        filled(value.response) ||
        (Array.isArray(value.tool_calls) && value.tool_calls.some(validToolCall)) ||
        (Array.isArray(value.tool_results) && value.tool_results.some(validToolResult)))
    );
  }

  function decodedText(decoded) {
    var keys = Object.keys(decoded);
    return keys.length === 1 && keys[0] === "response" ? decoded.response : JSON.stringify(decoded, null, 2);
  }

  function open(postId) {
    var strings = JSON.parse(document.getElementById("ai-debug-modal-strings").textContent);
    var info = null;
    var tab = "request";
    var raw = false;
    var body = null;
    var footer = null;
    var gone = false;

    function str(name, values) {
      return Object.keys(values || {}).reduce(function (text, key) {
        return text.replace("%{" + key + "}", values[key]);
      }, strings[name] || "");
    }

    // AiDecodedTranscript

    function format(value) {
      if (value === undefined || value === null) {
        return "";
      }
      return typeof value === "string" ? value : JSON.stringify(value, null, 2);
    }

    function heading(name) {
      return el("h2", "ai-decoded-transcript__heading", str(name));
    }

    function metadata(name, value) {
      return value
        ? [el("dl", "ai-decoded-transcript__metadata", [el("dt", "", str(name)), el("dd", "", value)])]
        : [];
    }

    function code(text) {
      var pre = el("pre", "ai-decoded-transcript__code", text);
      pre.dir = "ltr";
      return pre;
    }

    function section(kind, title, items) {
      var list = el("ol", "ai-decoded-transcript__list", items);
      list.setAttribute("role", "list");
      return el("section", "ai-decoded-transcript__section --" + kind, [heading(title), list]);
    }

    function transcript(decoded) {
      var out = el("div", "ai-decoded-transcript ai-debug-modal__preview");
      var calls = Array.isArray(decoded.tool_calls) ? decoded.tool_calls.filter(validToolCall) : [];
      var results = Array.isArray(decoded.tool_results) ? decoded.tool_results.filter(validToolResult) : [];
      var thinking = format(decoded.thinking);
      var response = format(decoded.response);
      if (thinking) {
        var details = el("details", "ai-decoded-transcript__thinking", [
          el("summary", "ai-decoded-transcript__summary", str("ai_decoded_transcript.thinking")),
          el("div", "ai-decoded-transcript__text", thinking),
        ]);
        details.open = true;
        out.append(details);
      }
      if (calls.length) {
        out.append(
          section(
            "tool-calls",
            "ai_decoded_transcript.tool_calls",
            calls.map(function (call) {
              return el(
                "li",
                "ai-decoded-transcript__item",
                [
                  el(
                    "h3",
                    "ai-decoded-transcript__item-heading",
                    format(call.name) || str("ai_decoded_transcript.tool")
                  ),
                ].concat(metadata("ai_decoded_transcript.call_id", format(call.id)), [
                  el("h4", "ai-decoded-transcript__label", str("ai_decoded_transcript.arguments")),
                  code(format(call.arguments)),
                ])
              );
            })
          )
        );
      }
      if (results.length) {
        out.append(
          section(
            "tool-results",
            "ai_decoded_transcript.tool_results",
            results.map(function (result) {
              var failed = result.is_error === true;
              var title = el(
                "h3",
                "ai-decoded-transcript__item-heading",
                str("ai_decoded_transcript.tool_result")
              );
              if (failed) {
                title.append(" ", el("span", "ai-decoded-transcript__error", str("ai_decoded_transcript.error")));
              }
              return el(
                "li",
                "ai-decoded-transcript__item" + (failed ? " --error" : ""),
                [title].concat(
                  metadata("ai_decoded_transcript.call_id", format(result.call_id)),
                  metadata("ai_decoded_transcript.type", format(result.type)),
                  [code(format(result.result))]
                )
              );
            })
          )
        );
      }
      if (response) {
        out.append(
          el("section", "ai-decoded-transcript__section --response", [
            heading("ai_decoded_transcript.response"),
            el("div", "ai-decoded-transcript__text", response),
          ])
        );
      }
      return out;
    }

    // AiPayloadViewer
    function payloadViewer(payload) {
      var out = el("div", "ai-payload-viewer --unbounded ai-debug-modal__preview");
      if (!payload) {
        out.append(el("p", "ai-payload-viewer__empty", str("payload_unavailable")));
        return out;
      }
      var content = payload;
      if (payload.length <= JSON_FORMAT_LIMIT) {
        try {
          content = JSON.stringify(JSON.parse(payload), null, 2);
        } catch (e) {
          // Not JSON: as it is.
        }
      }
      out.append(el("pre", "ai-payload-viewer__content", el("code", "", content)));
      return out;
    }

    // The stats

    function seconds(milliseconds) {
      return milliseconds == null ? null : (milliseconds / 1000).toFixed(1);
    }

    function duration() {
      var total = seconds(info.duration_msecs);
      var first = seconds(info.time_to_first_token_msecs);
      if (total === null) {
        return str("duration_unavailable");
      }
      return first === null
        ? str("duration_without_first_token", { duration_seconds: total })
        : str("duration", { duration_seconds: total, first_token_seconds: first });
    }

    function line(label, parts) {
      return el(
        "p",
        "ai-debug-modal__stats-line",
        [el("strong", "ai-debug-modal__stats-line__label", str(label)), " "].concat(parts)
      );
    }

    function usage(label, prefix) {
      var read = info[prefix + "cache_read_tokens"];
      var write = info[prefix + "cache_write_tokens"];
      var spending = info[prefix + "spending"];
      var parts = [
        str("tokens_summary", {
          request_tokens: format(info[prefix + "request_tokens"]),
          response_tokens: format(info[prefix + "response_tokens"]),
        }),
      ];
      if (read > 0 || write > 0) {
        var name = read > 0 && write > 0 ? "cache_both" : read > 0 ? "cache_read_only" : "cache_write_only";
        parts.push(" ", el("span", "ai-debug-modal__stats-line__cache", str(name, { read: read, write: write })));
      }
      if (spending != null && Number(spending) !== 0) {
        parts.push(" ", el("span", "ai-debug-modal__stats-line__cost", ": $" + Number(spending).toFixed(4)));
      }
      return line(label, parts);
    }

    function stats() {
      var time = line("duration_label", [duration()]);
      time.classList.add("ai-debug-modal__duration");
      var out = el("div", "ai-debug-modal__stats", [usage("this_turn", ""), time]);
      if (
        info.conversation_spending != null ||
        info.conversation_request_tokens > 0 ||
        info.conversation_response_tokens > 0 ||
        info.conversation_cache_read_tokens > 0 ||
        info.conversation_cache_write_tokens > 0
      ) {
        out.append(usage("whole_conversation", "conversation_"));
      }
      return out;
    }

    // The modal

    function button(className, label, icon, action) {
      var out = el("button", "btn " + (icon ? "btn-icon-text " : "btn-text ") + className);
      out.type = "button";
      if (icon) {
        out.innerHTML = Discourse.cooked.icon(icon);
      }
      out.append(el("span", "d-button-label", label));
      if (action) {
        out.addEventListener("click", action);
      } else {
        out.disabled = true;
      }
      return out;
    }

    function pill(name) {
      var link = el("a", tab === name ? "active" : "", str(name));
      link.href = "";
      link.addEventListener("click", function (event) {
        event.preventDefault();
        event.stopPropagation();
        tab = name;
        raw = false;
        draw();
      });
      return el("li", "", link);
    }

    function draw() {
      if (gone) {
        return;
      }
      var payload = info && (tab === "request" ? info.raw_request_payload : info.raw_response_payload);
      var decodable = tab === "response" && Boolean(info) && isDecoded(info.decoded_response);
      var decoded = decodable && !raw;
      body.replaceChildren(el("ul", "nav nav-pills ai-debug-modal__nav", [pill("request"), pill("response")]));
      if (info) {
        body.append(stats(), decoded ? transcript(info.decoded_response) : payloadViewer(payload));
      }

      footer.replaceChildren();
      if (info && info.prev_log_id) {
        footer.append(
          button("ai-debug-modal__previous", str("previous_log"), "angles-left", function () {
            load("/discourse-ai/ai-bot/show-debug-info/" + info.prev_log_id + ".json");
          })
        );
      }
      if (info && info.next_log_id) {
        footer.append(
          button("ai-debug-modal__next", str("next_log"), "angles-right", function () {
            load("/discourse-ai/ai-bot/show-debug-info/" + info.next_log_id + ".json");
          })
        );
      }
      var actions = el("div", "ai-debug-modal__copy-actions");
      if (decodable) {
        actions.append(
          button("btn-default ai-debug-modal__response-toggle", str(raw ? "view_decoded" : "view_raw"), null, function () {
            raw = !raw;
            draw();
          })
        );
      }
      var value = decoded ? decodedText(info.decoded_response) : payload;
      var label = str(tab === "request" ? "copy_request" : "copy_response");
      var copy = button((value ? "copy-button " : "") + "btn-default ai-debug-modal__copy", label, "copy", value ? function () {
        navigator.clipboard.writeText(value).then(function () {
          copy.classList.add("ok");
          copy.querySelector(".d-icon").outerHTML = Discourse.cooked.icon("check");
          copy.querySelector(".d-button-label").textContent = str("copied");
          setTimeout(function () {
            if (copy.isConnected) {
              draw();
            }
          }, COPIED_MS);
        }, showError);
      } : null);
      actions.append(copy);
      footer.append(actions);
    }

    function load(path) {
      raw = false;
      getJson(path).then(function (result) {
        info = result;
        draw();
      }, showError);
    }

    Discourse.modal.show({
      className: "ai-debug-modal",
      title: str("title"),
      body: function (element) {
        body = element;
      },
      footer: function (element) {
        footer = element;
        draw();
      },
      onClose: function () {
        gone = true;
      },
    });
    load("/discourse-ai/ai-bot/post/" + Number(postId) + "/show-debug-info.json");
  }

  document.addEventListener("click", function (event) {
    var button = event.target.closest(".post-action-menu__debug-ai");
    var article = button && button.closest("article[data-post-id]");
    if (article) {
      open(article.dataset.postId);
    }
  });
})();
