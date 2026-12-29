// discourse-ai's docked composer (components/ai-bot-docked-composer.gjs
// with core's docked-composer.gjs, services/ai-bot-docked-submit.js and
// ai-bot-streaming-state.js): the composer at the bottom of a conversation
// with the bot, in the floating one's place. The server draws it
// (src/plugins/ai/ai_bot/docked.rs) with its data in
// #ai-docked-composer-data; its editor is the composer's, through
// Discourse.composerRichEditor (composer.js). What the bot is writing
// comes from discourse-ai-bot.js's ai-bot:started and ai-bot:finished.
(function () {
  "use strict";

  if (!Discourse.once("ai-docked-composer")) {
    return;
  }

  var SCROLL_TO_BOTTOM_THRESHOLD = 100;
  var DRAFT_KEY = "discourse_ai-bot-docked-draft-";
  // How long the row of a reply to come waits for it.
  var PENDING_MS = 10000;
  // Between two chunks of a reply under way.
  var IDLE_MS = 15000;

  // The composer on the page.
  var docked = null;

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
      options.body = new URLSearchParams(form);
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

  function icon(name) {
    return (
      '<svg class="fa d-icon d-icon-' + name + ' svg-icon fa-width-auto svg-string" width="1em" height="1em" aria-hidden="true" xmlns="http://www.w3.org/2000/svg"><use href="#' +
      name + '"></use></svg>'
    );
  }

  function setIcon(button, name, title) {
    button.title = title;
    var current = button.querySelector(".d-icon");
    if (!current.classList.contains("d-icon-" + name)) {
      current.outerHTML = icon(name);
    }
  }

  // Storage that is blocked keeps nothing, and the page goes on.
  function readDraft(key) {
    try {
      return window.localStorage.getItem(key) || "";
    } catch (e) {
      return "";
    }
  }

  function writeDraft(key, value) {
    try {
      if (value) {
        window.localStorage.setItem(key, value);
      } else {
        window.localStorage.removeItem(key);
      }
    } catch (e) {
      // Not kept.
    }
  }

  function postElement(id) {
    return document.querySelector('article[data-post-id="' + Number(id) + '"]');
  }

  // capabilities.isMobileDevice
  function isMobileDevice() {
    var ua = navigator.userAgent || "";
    return ua.indexOf("Mobile") !== -1 && ua.indexOf("iPad") === -1;
  }

  // capabilities.isIOS
  function isIOS() {
    var classes = document.documentElement.classList;
    return classes.contains("ios-device") || classes.contains("ipados-device");
  }

  // AiBotKeyboardScroll (lib/ai-bot-keyboard-scroll.js): while the keyboard
  // is up the posts scroll on their own above the composer. Their space
  // stays in the topic, so the document keeps its position.
  function KeyboardScroll(composer, onScroll) {
    this.composer = composer;
    this.onScroll = onScroll;
    this.stream = null;
  }

  KeyboardScroll.prototype.open = function (stream) {
    if (!stream || this.stream === stream) {
      return;
    }
    this.close(false);
    this.stream = stream;
    var rect = stream.getBoundingClientRect();
    // The last post's margin can collapse through the stream: up to what
    // follows it.
    var next = stream.nextElementSibling;
    var nextTop = next ? next.getBoundingClientRect().top : rect.bottom;
    this.spacer = document.createElement("div");
    this.spacer.setAttribute("aria-hidden", "true");
    this.spacer.style.height = Math.max(rect.height, nextTop - rect.top) + "px";
    stream.before(this.spacer);
    document.documentElement.classList.add("ai-bot-keyboard-scroll");
    stream.classList.add("ai-bot-keyboard-scroll__posts");
    this.fit();
    stream.scrollTop = stream.getBoundingClientRect().top - rect.top;
    stream.addEventListener("scroll", this.onScroll, { passive: true });
    this.observer = new MutationObserver(this.onScroll);
    this.observer.observe(stream, { childList: true, characterData: true, subtree: true });
    this.onScroll();
  };

  KeyboardScroll.prototype.fit = function () {
    var stream = this.stream;
    if (!stream) {
      return;
    }
    var header = document.querySelector(".d-header");
    var bottom = this.composer.getBoundingClientRect().top;
    var top = Math.max(0, Math.min(bottom, header ? header.getBoundingClientRect().bottom : 0));
    var rect = stream.getBoundingClientRect();
    var column = this.spacer.getBoundingClientRect();
    this.fittedTop = top;
    stream.style.setProperty("--stream-top", stream.offsetTop + top - rect.top + "px");
    stream.style.setProperty("--stream-left", stream.offsetLeft + column.left - rect.left + "px");
    stream.style.setProperty("--stream-width", column.width + "px");
    stream.style.setProperty("--stream-height", Math.max(1, bottom - top) + "px");
  };

  KeyboardScroll.prototype.close = function (restore) {
    cancelAnimationFrame(this.restoreFrame);
    var stream = this.stream;
    if (!stream) {
      return;
    }
    // Read while the stream still scrolls.
    var anchor = restore ? this.readingPosition() : null;
    this.observer.disconnect();
    this.stream = null;
    stream.removeEventListener("scroll", this.onScroll);
    stream.classList.remove("ai-bot-keyboard-scroll__posts");
    ["--stream-top", "--stream-left", "--stream-width", "--stream-height"].forEach(function (property) {
      stream.style.removeProperty(property);
    });
    document.documentElement.classList.remove("ai-bot-keyboard-scroll");
    this.spacer.remove();
    if (!anchor) {
      return;
    }
    var restorePosition = function () {
      var post = stream.querySelector('[data-post-number="' + anchor.number + '"]');
      if (post && stream.isConnected) {
        window.scrollBy(0, post.getBoundingClientRect().top - anchor.top);
      }
    };
    // Before the first paint, then once WebKit has put the keyboard away
    // and the composer is back in the page.
    restorePosition();
    var self = this;
    this.restoreFrame = requestAnimationFrame(function () {
      self.restoreFrame = requestAnimationFrame(restorePosition);
    });
  };

  KeyboardScroll.prototype.readingPosition = function () {
    var rect = this.stream.getBoundingClientRect();
    var middle = (rect.top + rect.bottom) / 2;
    var posts = this.stream.querySelectorAll("[data-post-number]");
    var post = null;
    for (var i = 0; i < posts.length; i++) {
      post = posts[i];
      if (post.getBoundingClientRect().bottom > middle) {
        break;
      }
    }
    return (
      post && {
        number: post.dataset.postNumber,
        // WebKit can move the whole stream as it puts the keyboard away.
        top: this.fittedTop + (post.getBoundingClientRect().top - rect.top),
      }
    );
  };

  function setup(root, page) {
    var strings = page.strings;
    var textarea = root.querySelector("textarea.d-editor-input");
    var container = root.querySelector(".d-editor-container");
    var wrapper = root.querySelector(".d-editor-textarea-wrapper");
    var header = root.querySelector(".docked-composer__header");
    var submitButton = root.querySelector(".docked-composer__submit-btn");
    var toolbarToggle = root.querySelector(".ai-bot-docked-composer__toolbar-toggle");
    var modeToggle = root.querySelector(".composer-toggle-switch");
    var fileInput = root.querySelector("#ai-bot-docked-file-uploader");
    var draftKey = DRAFT_KEY + page.topic_id;
    var submitOnEnter = !isMobileDevice() && !page.send_on_meta_enter;

    var gone = false;
    var sending = false;
    var editing = null;
    var uploads = [];
    var uploading = [];
    // The post being written (AiBotStreamingState).
    var streaming = null;
    var idleTimer = null;

    // The editor, in the member's composition mode.
    var bar = null;
    var rich = null;
    var opening = null;
    var richMode = false;

    function editorElement() {
      return rich ? rich.editor.view.dom : textarea;
    }

    function focus() {
      if (rich) {
        rich.editor.focus();
      } else {
        textarea.focus();
      }
    }

    function drawMode() {
      container.classList.toggle("--rich-editor-enabled", richMode);
      container.classList.toggle("--markdown-editor-enabled", !richMode);
      textarea.hidden = Boolean(rich);
      if (modeToggle) {
        Discourse.composerRichEditor.drawToggle(modeToggle, richMode);
      }
    }

    // What the editor cannot hold: the markdown editor, saved.
    function richFailed(error) {
      closeRich();
      richMode = false;
      Discourse.composerRichEditor.saveMode(false);
      drawMode();
      Discourse.composerRichEditor.failed(error);
    }

    function openRich(focused) {
      if (rich || opening) {
        return;
      }
      var api = Discourse.composerRichEditor;
      var submitKey = function () {
        submit();
        return false;
      };
      var keys = Object.assign({}, bar.keymap, {
        "Mod+Enter": submitKey,
        "ctrl+Enter": submitKey,
        // Only in a paragraph of its own: in a list or a quote it goes on.
        Enter: function () {
          var from = rich && rich.editor.view.state.selection.$from;
          if (!submitOnEnter || !from || from.depth !== 1 || from.parent.type.name !== "paragraph") {
            return true;
          }
          return submitKey();
        },
      });
      var mine = api.create(root, textarea, toggleRich, Object.assign({}, bar, { keymap: keys })).then(function (handle) {
        // Superseded: switched back, or another page.
        if (opening !== mine) {
          handle.destroy();
          return;
        }
        opening = null;
        rich = handle;
        api.autocompletes(handle.editor.textManipulation, mentionContext);
        drawMode();
        if (focused) {
          handle.editor.focus();
        }
      });
      opening = mine;
      mine.catch(function (error) {
        if (opening === mine) {
          richFailed(error);
        }
      });
    }

    function closeRich() {
      if (rich) {
        rich.destroy();
        rich = null;
      }
      opening = null;
    }

    function toggleRich() {
      richMode = !richMode;
      if (richMode) {
        openRich(true);
      } else {
        closeRich();
      }
      drawMode();
      if (!richMode) {
        textarea.focus();
      }
      Discourse.composerRichEditor.saveMode(richMode);
    }

    function mentionContext() {
      return Promise.resolve({ topicId: page.topic_id, categoryId: null, prioritizedUserId: null });
    }

    function setupEditor() {
      // No composer, no toolbar: the textarea alone.
      var api = Discourse.composerRichEditor;
      if (!api || gone) {
        return;
      }
      bar = api.toolbar(
        root,
        textarea,
        function () {
          return rich && rich.editor;
        },
        {
          upload: function () {
            fileInput.click();
          },
        }
      );
      textarea.addEventListener("keydown", bar.keydown);
      api.autocompletes(bar.plain, mentionContext);
      // After the autocompletes, whose Enter picks what they show.
      textarea.addEventListener("keydown", onKeydown);
      if (modeToggle) {
        modeToggle.addEventListener("mousedown", function (event) {
          event.preventDefault();
        });
        modeToggle.addEventListener("click", toggleRich);
      }
      richMode = Boolean(modeToggle) && api.rich();
      drawMode();
      if (richMode) {
        openRich(false);
      }
    }

    // onKeyDownSubmit
    function onKeydown(event) {
      if (event.key === "m" && event.ctrlKey && !event.metaKey && !event.altKey && !event.shiftKey && modeToggle) {
        event.preventDefault();
        toggleRich();
        return;
      }
      // Safari's Enter that confirms an IME's text is keyCode 229.
      if (
        event.key !== "Enter" || event.defaultPrevented || event.isComposing || event.keyCode === 229 || event.altKey
      ) {
        return;
      }
      if (event.metaKey || event.ctrlKey || (submitOnEnter && !event.shiftKey)) {
        event.preventDefault();
        submit();
      }
    }

    // syncAutoResizeHeight. Ember leaves it to `field-sizing: content` where
    // there is one, but a short draft is then one line high above the
    // keyboard, with the toolbar's toggle over the send button: a height
    // that may shrink keeps the two apart.
    function autoResize() {
      textarea.style.height = "auto";
      textarea.style.height = "max(var(--docked-composer-input-min-height), " + textarea.scrollHeight + "px)";
    }

    function setReply(value) {
      textarea.value = value;
      if (rich) {
        try {
          if (!rich.editor.setValue(value)) {
            richFailed({ name: "UnsupportedTokenError" });
          }
        } catch (error) {
          richFailed(error);
        }
      }
      changed();
    }

    function changed() {
      writeDraft(draftKey, textarea.value);
      autoResize();
      sync();
    }

    function canSubmit() {
      return (
        !sending && !streaming && !uploading.length &&
        (textarea.value.trim().length >= page.min_length || uploads.length > 0)
      );
    }

    function sync() {
      setIcon(submitButton, streaming ? "pause" : "paper-plane", streaming ? strings.stop : strings.send);
      submitButton.disabled = !streaming && !canSubmit();
      submitButton.classList.toggle("is-loading", sending);
      drawIndicator();
    }

    // Uploads

    function drawUploads() {
      if (gone) {
        return;
      }
      var box = root.querySelector(".docked-composer__uploads");
      if (!uploads.length && !uploading.length) {
        if (box) {
          box.remove();
        }
        sync();
        return;
      }
      if (!box) {
        box = document.createElement("div");
        box.className = "docked-composer__uploads";
        root.querySelector(".docked-composer__inner").after(box);
      }
      box.textContent = "";
      var add = function (name, progress, buttonClass, remove) {
        var row = document.createElement("div");
        row.className = "docked-composer__upload" + (progress === null ? "" : " docked-composer__upload--in-progress");
        var label = document.createElement("span");
        label.className = "docked-composer__upload-filename";
        label.textContent = name;
        row.appendChild(label);
        if (progress !== null) {
          var percent = document.createElement("span");
          percent.className = "docked-composer__upload-progress";
          percent.textContent = progress + "%";
          row.appendChild(percent);
        }
        var button = document.createElement("button");
        button.type = "button";
        button.className = "btn no-text btn-icon " + buttonClass;
        button.innerHTML = icon("xmark");
        button.addEventListener("click", remove);
        row.appendChild(button);
        box.appendChild(row);
      };
      uploads.forEach(function (upload) {
        add(upload.original_filename, null, "btn-transparent docked-composer__upload-remove", function () {
          uploads = uploads.filter(function (u) {
            return u !== upload;
          });
          drawUploads();
        });
      });
      uploading.forEach(function (upload) {
        add(upload.name, upload.progress, "btn-flat docked-composer__upload-cancel", function () {
          upload.xhr.abort();
        });
      });
      sync();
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
      Object.keys(headers).forEach(function (name) {
        xhr.setRequestHeader(name, headers[name]);
      });
      xhr.upload.addEventListener("progress", function (event) {
        if (event.lengthComputable) {
          upload.progress = Math.round((event.loaded / event.total) * 100);
          drawUploads();
        }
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
        } else if (!gone) {
          showError(json && json.errors ? json.errors.join("\n") : xhr.statusText);
        }
      });
      xhr.addEventListener("error", function () {
        showError(file.name);
      });
      xhr.addEventListener("loadend", function () {
        uploading = uploading.filter(function (u) {
          return u !== upload;
        });
        drawUploads();
      });
      xhr.send(body);
    }

    // Sending

    function submit() {
      if (!canSubmit()) {
        return;
      }
      sending = true;
      sync();
      (editing ? submitEdit() : submitReply()).then(
        function () {
          sending = false;
          uploads = [];
          if (gone) {
            writeDraft(draftKey, "");
            return;
          }
          setReply("");
          drawUploads();
          focus();
        },
        function (error) {
          sending = false;
          sync();
          showError(error);
        }
      );
    }

    // AiBotDockedSubmit#submitReply, then the component's onSubmit.
    function submitReply() {
      var raw = textarea.value;
      if (uploads.length) {
        raw +=
          (raw ? "\n\n" : "") +
          uploads
            .map(function (upload) {
              return Discourse.uploadMarkdown(upload) + "\n";
            })
            .join("");
      }
      var form = { raw: raw, topic_id: page.topic_id, nested_post: true };
      if (page.agent_id) {
        form.ai_agent_id = page.agent_id;
        form["topic_custom_fields[ai_agent_id]"] = page.agent_id;
      }
      if (page.llm_model_id) {
        form.ai_llm_model_id = page.llm_model_id;
        form["topic_custom_fields[ai_llm_model_id]"] = page.llm_model_id;
      }
      return ajax("POST", "/posts.json", form).then(function (result) {
        if (gone) {
          return;
        }
        // Held for review: the topic's pending posts, and no reply to come.
        if (result.action === "enqueued") {
          Discourse.topicRoute.pendingPostAdded();
          return;
        }
        var post = result.post || result;
        // New posts come to the page that has the topic's end.
        if (!Discourse.topicRoute.atTopicEnd()) {
          Discourse.topicRoute.routeToPost(
            basePath() + "/t/" + (post.topic_slug || "topic") + "/" + post.topic_id + "/" + post.post_number,
            {}
          );
          return;
        }
        if (!page.external) {
          showPlaceholder();
        }
        scrollPostsToBottom("instant");
        scrollToTopWhenReady(post.post_number);
      });
    }

    function submitEdit() {
      return ajax("PUT", "/posts/" + editing.id + ".json", { "post[raw]": textarea.value }).then(function () {
        editing = null;
        drawEditing();
      });
    }

    function startEditing(id) {
      ajax("GET", "/posts/" + Number(id) + ".json").then(function (post) {
        if (gone) {
          return;
        }
        editing = post;
        drawEditing();
        setReply(post.raw || "");
        focus();
      }, showError);
    }

    function drawEditing() {
      header.textContent = "";
      if (!editing) {
        return;
      }
      var box = document.createElement("div");
      box.className = "ai-bot-docked-composer__editing";
      var text = document.createElement("span");
      text.className = "ai-bot-docked-composer__editing-text";
      var avatar = document.createElement("img");
      avatar.alt = "";
      avatar.className = "avatar";
      avatar.width = avatar.height = 24;
      avatar.title = editing.username;
      avatar.src = (editing.avatar_template || "").replace("{size}", 48);
      text.append(avatar, " " + strings.editing_post);
      var dismiss = document.createElement("button");
      dismiss.type = "button";
      dismiss.className = "btn no-text btn-icon btn-transparent ai-bot-docked-composer__editing-dismiss";
      dismiss.innerHTML = icon("xmark");
      dismiss.addEventListener("click", function () {
        editing = null;
        drawEditing();
        setReply("");
      });
      box.append(text, dismiss);
      header.appendChild(box);
    }

    // The bot's reply

    var placeholder = null;
    var pendingTimer = null;
    var swapObserver = null;
    var endObserver = null;

    function hidePlaceholder() {
      clearTimeout(pendingTimer);
      if (placeholder) {
        placeholder.remove();
        placeholder = null;
      }
    }

    function showPlaceholder() {
      var template = document.getElementById("ai-bot-reply-placeholder-template");
      hidePlaceholder();
      if (!template) {
        return;
      }
      placeholder = template.content.firstElementChild.cloneNode(true);
      placePlaceholder();
      pendingTimer = setTimeout(hidePlaceholder, PENDING_MS);
    }

    // Above the composer, or with the posts while they scroll on their own.
    function placePlaceholder() {
      var stream = keyboard.stream;
      if (!placeholder || (placeholder.isConnected && placeholder.parentNode === (stream || root.parentNode))) {
        return;
      }
      if (stream) {
        var remaining = stream.scrollHeight - stream.clientHeight - stream.scrollTop;
        stream.appendChild(placeholder);
        if (remaining <= SCROLL_TO_BOTTOM_THRESHOLD) {
          scrollPostsToBottom("instant");
        }
      } else {
        root.before(placeholder);
      }
      alignWithPost();
    }

    function swapPlaceholder(id) {
      var post = postElement(id);
      if (!post) {
        return false;
      }
      post.classList.add("ai-bot-streaming-placeholder");
      hidePlaceholder();
      return true;
    }

    function finished() {
      clearTimeout(idleTimer);
      if (!streaming) {
        return;
      }
      streaming = null;
      sync();
    }

    function replyStarted(id) {
      clearTimeout(idleTimer);
      idleTimer = setTimeout(finished, IDLE_MS);
      if (streaming === id) {
        return;
      }
      streaming = id;
      sync();
      if (swapObserver) {
        swapObserver.disconnect();
      }
      if (swapPlaceholder(id)) {
        return;
      }
      swapObserver = new MutationObserver(function () {
        if (swapPlaceholder(id)) {
          swapObserver.disconnect();
        }
      });
      swapObserver.observe(document.querySelector(".topic-area") || document.body, { childList: true, subtree: true });
    }

    function replyFinished(id) {
      if (!streaming || streaming === id) {
        finished();
      }
      hidePlaceholder();
      if (swapObserver) {
        swapObserver.disconnect();
      }
      var post = postElement(id);
      if (!post) {
        return;
      }
      if (endObserver) {
        endObserver.disconnect();
      }
      var release = function () {
        requestAnimationFrame(function () {
          post.classList.remove("ai-bot-streaming-placeholder");
        });
      };
      if (!post.classList.contains("streaming")) {
        release();
        return;
      }
      endObserver = new MutationObserver(function () {
        if (!post.classList.contains("streaming")) {
          endObserver.disconnect();
          release();
        }
      });
      endObserver.observe(post, { attributes: true, attributeFilter: ["class"] });
    }

    function stopStreaming() {
      var id = streaming;
      ajax("POST", "/discourse-ai/ai-bot/post/" + id + "/stop-streaming")
        .then(function () {
          var post = postElement(id);
          if (post) {
            post.classList.remove("streaming");
          }
        }, showError)
        .then(function () {
          if (streaming === id) {
            finished();
          }
        });
    }

    // Scrolling

    var contentBelow = false;
    var spacer = null;
    var keyboard = new KeyboardScroll(root, checkScroll);

    function scrollPostsToBottom(behavior) {
      var scroller = keyboard.stream || document.scrollingElement;
      scroller.scrollTo({ top: scroller.scrollHeight, behavior: behavior });
    }

    // scrollUserPostToTopWhenReady; the live stream may take longer than
    // the 60 frames Ember gives a post it already has.
    function scrollToTopWhenReady(number) {
      var until = Date.now() + PENDING_MS;
      var attempt = function () {
        if (gone) {
          return;
        }
        var post = document.getElementById("post_" + number);
        if (post) {
          var stream = post.closest(".ai-bot-keyboard-scroll__posts");
          var top = post.getBoundingClientRect().top - (stream ? stream.getBoundingClientRect().top : 0) - 10;
          (stream || window).scrollBy({ top: top });
        } else if (Date.now() < until) {
          requestAnimationFrame(attempt);
        }
      };
      requestAnimationFrame(attempt);
    }

    function drawIndicator() {
      var button = root.querySelector(".ai-bot-scroll-indicator");
      if (!contentBelow) {
        if (button) {
          button.remove();
        }
        return;
      }
      if (!button) {
        button = document.createElement("button");
        button.type = "button";
        button.addEventListener("click", function () {
          scrollPostsToBottom("smooth");
        });
        root.appendChild(button);
      }
      var state = streaming ? "ai-bot-scroll-indicator ai-bot-scroll-indicator--streaming" : "ai-bot-scroll-indicator";
      if (button.className === state) {
        return;
      }
      button.className = state;
      button.setAttribute("aria-label", streaming ? strings.streaming_below : strings.scroll_to_bottom);
      var dot = '<span class="ai-bot-scroll-indicator__dot"></span>';
      button.innerHTML = streaming
        ? '<span class="ai-bot-scroll-indicator__dots">' + dot + dot + dot + "</span>"
        : icon("chevron-down");
    }

    function checkScroll() {
      document.documentElement.style.setProperty("--ai-docked-composer-height", root.offsetHeight + "px");
      var stream = keyboard.stream;
      var scroller = stream || document.documentElement;
      var scrollable = scroller.scrollHeight - (stream ? stream.clientHeight : window.innerHeight);
      var below = scrollable > 0 && scrollable - (stream ? stream.scrollTop : window.scrollY) > SCROLL_TO_BOTTOM_THRESHOLD;
      if (below !== contentBelow) {
        contentBelow = below;
        root.classList.toggle("docked-composer--at-bottom", !below);
        drawIndicator();
      }
    }

    function alignWithPost() {
      var contents = document.querySelector(".topic-post .contents");
      var inner = root.querySelector(".docked-composer__inner");
      [root, placeholder].forEach(function (el) {
        if (!el) {
          return;
        }
        if (contents) {
          var offset = contents.getBoundingClientRect().left - inner.getBoundingClientRect().left;
          el.style.setProperty("--docked-composer-content-offset", Math.max(0, Math.round(offset)) + "px");
        } else {
          el.style.removeProperty("--docked-composer-content-offset");
        }
      });
    }

    function positionAboveKeyboard() {
      var viewport = window.visualViewport;
      var top = viewport.offsetTop;
      // WebKit holds back the visual viewport's scroll events during a touch
      // scroll: where the fixed composer is says how far it moved.
      if (isIOS() && viewport.scale === 1 && root.classList.contains("docked-composer--keyboard-open")) {
        top = root.offsetTop - root.getBoundingClientRect().top;
      }
      root.style.bottom = "calc(100% - " + top + "px - var(--ai-composer-viewport-height))";
      root.style.setProperty("--ai-composer-viewport-top", top + "px");
    }

    function onWindowScroll() {
      checkScroll();
      if (spacer && isIOS()) {
        positionAboveKeyboard();
      }
    }

    function onViewportChange() {
      root.style.setProperty("--docked-composer-max-resize-offset", Math.floor(window.innerHeight / 2) + "px");
      alignWithPost();
      var viewport = window.visualViewport;
      if (!viewport) {
        return;
      }
      var height = viewport.height;
      if (
        height < 0 && screen.height > screen.width &&
        window.matchMedia("(display-mode: standalone) and (orientation: landscape)").matches
      ) {
        // Opened in landscape, iOS can take the difference of the screen's
        // sides off twice.
        height += (screen.height - screen.width) / viewport.scale;
      }
      if (height > 0 && document.documentElement.clientHeight - height > 100) {
        // The composer leaves the page: its space stays.
        if (!spacer) {
          spacer = document.createElement("div");
          spacer.setAttribute("aria-hidden", "true");
          spacer.style.height = root.offsetHeight + "px";
          root.before(spacer);
        }
        root.style.left = viewport.offsetLeft + "px";
        root.style.width = viewport.width + "px";
        root.style.setProperty("--ai-composer-viewport-height", height + "px");
        positionAboveKeyboard();
        root.classList.add("docked-composer--keyboard-open");
        if (isIOS() && viewport.scale === 1) {
          if (keyboard.stream || root.contains(document.activeElement)) {
            keyboard.open(document.getElementById("posts"));
            keyboard.fit();
          }
        } else {
          keyboard.close(true);
        }
        placePlaceholder();
        return;
      }
      keyboard.close(true);
      if (spacer) {
        spacer.remove();
        spacer = null;
      }
      root.classList.remove("docked-composer--keyboard-open");
      ["bottom", "left", "width", "--ai-composer-viewport-top", "--ai-composer-viewport-height"].forEach(function (property) {
        root.style.removeProperty(property);
      });
      placePlaceholder();
    }

    textarea.addEventListener("input", changed);
    textarea.addEventListener("focus", function () {
      wrapper.classList.add("in-focus");
    });
    textarea.addEventListener("blur", function () {
      wrapper.classList.remove("in-focus");
    });
    wrapper.addEventListener(
      "paste",
      function (event) {
        var clipboard = event.clipboardData;
        // Fields inside the editor, like an image's alt text, paste too.
        if (
          document.activeElement !== editorElement() || !clipboard || !clipboard.files.length ||
          Array.from(clipboard.types).indexOf("text/plain") !== -1
        ) {
          return;
        }
        event.preventDefault();
        event.stopPropagation();
        Array.from(clipboard.files).forEach(function (file) {
          uploadFile(file, true);
        });
      },
      true
    );
    fileInput.addEventListener("change", function () {
      Array.from(fileInput.files).forEach(function (file) {
        uploadFile(file, false);
      });
      fileInput.value = "";
    });
    submitButton.addEventListener("click", function () {
      if (streaming) {
        stopStreaming();
      } else {
        submit();
      }
    });
    toolbarToggle.addEventListener("click", function () {
      var hidden = root.classList.toggle("docked-composer--toolbar-hidden");
      setIcon(toolbarToggle, hidden ? "plus" : "xmark", hidden ? strings.show_toolbar : strings.hide_toolbar);
    });

    textarea.value = readDraft(draftKey);
    autoResize();
    sync();

    var resizes = new ResizeObserver(function () {
      checkScroll();
      keyboard.fit();
    });
    resizes.observe(document.body);
    resizes.observe(root);
    window.addEventListener("scroll", onWindowScroll, { passive: true });
    window.addEventListener("resize", onViewportChange);
    if (window.visualViewport) {
      window.visualViewport.addEventListener("resize", onViewportChange);
      window.visualViewport.addEventListener("scroll", onViewportChange);
    }
    checkScroll();
    onViewportChange();

    // composer.js is deferred: on a full load it runs after this.
    if (document.readyState === "loading") {
      document.addEventListener("DOMContentLoaded", setupEditor, { once: true });
    } else {
      setupEditor();
    }

    return {
      focus: focus,
      edit: startEditing,
      quote: function (text) {
        if (rich) {
          rich.editor.textManipulation.insertBlock(text);
          rich.editor.focus();
        } else {
          Discourse.composerRichEditor.insertBlock(textarea, text);
          changed();
          textarea.focus();
        }
      },
      started: replyStarted,
      finished: replyFinished,
      destroy: function () {
        gone = true;
        keyboard.close(false);
        closeRich();
        uploading.forEach(function (upload) {
          upload.xhr.abort();
        });
        clearTimeout(idleTimer);
        clearTimeout(pendingTimer);
        resizes.disconnect();
        [swapObserver, endObserver].forEach(function (observer) {
          if (observer) {
            observer.disconnect();
          }
        });
        window.removeEventListener("scroll", onWindowScroll);
        window.removeEventListener("resize", onViewportChange);
        if (window.visualViewport) {
          window.visualViewport.removeEventListener("resize", onViewportChange);
          window.visualViewport.removeEventListener("scroll", onViewportChange);
        }
        document.documentElement.style.removeProperty("--ai-docked-composer-height");
      },
    };
  }

  // topic:edit-post, topic:quote-post and page:compose-reply: ahead of
  // composer.js, whose composer is hidden here.
  document.addEventListener(
    "click",
    function (event) {
      if (!docked || !(event.target instanceof Element)) {
        return;
      }
      var edit = event.target.closest(".post-action-menu__edit, .small-action-edit");
      var article = edit && edit.closest("article[data-post-id]");
      if (article) {
        docked.edit(article.dataset.postId);
      } else if (
        event.target.closest(".post-action-menu__reply, .topic-footer-main-buttons .create, .reply-to-post")
      ) {
        docked.focus();
      } else {
        return;
      }
      event.preventDefault();
      event.stopImmediatePropagation();
    },
    true
  );

  document.addEventListener(
    "composer:edit",
    function (event) {
      if (docked && event.detail && event.detail.postId) {
        event.stopImmediatePropagation();
        docked.edit(event.detail.postId);
      }
    },
    true
  );

  document.addEventListener(
    "composer:quote",
    function (event) {
      if (docked && event.detail && event.detail.quote) {
        event.stopImmediatePropagation();
        docked.quote(event.detail.quote);
      }
    },
    true
  );

  document.addEventListener("ai-bot:started", function (event) {
    if (docked) {
      docked.started(event.detail.postId);
    }
  });

  document.addEventListener("ai-bot:finished", function (event) {
    if (docked) {
      docked.finished(event.detail.postId);
    }
  });

  Discourse.onPage(function () {
    var root = document.querySelector(".ai-bot-docked-composer");
    var data = document.getElementById("ai-docked-composer-data");
    if (!root || !data) {
      return null;
    }
    var mine = (docked = setup(root, JSON.parse(data.textContent)));
    return function () {
      mine.destroy();
      if (docked === mine) {
        docked = null;
      }
    };
  });
})();
