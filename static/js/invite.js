// The invite page (controllers/invites/show.js with CodeLoginForm): a
// signed-in member accepts with one button; anyone else either asks for a
// login code (the email step the page renders, then the code and username
// steps drawn here) or fills the signup form, which PUTs to
// /invites/show/:key.
(function () {
  "use strict";

  if (!Discourse.once("invite")) {
    return;
  }

  var RESEND_COOLDOWN_SECONDS = 30;

  function strings() {
    var el = document.getElementById("invite-strings");
    try {
      return el ? JSON.parse(el.textContent) : {};
    } catch (e) {
      return {};
    }
  }

  function escape(text) {
    var div = document.createElement("div");
    div.textContent = text == null ? "" : String(text);
    return div.innerHTML;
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

  function button(classes, label, type) {
    return (
      '<button class="btn ' +
      classes +
      '" type="' +
      (type || "button") +
      '"><span class="d-button-label">' +
      escape(label) +
      "</span></button>"
    );
  }

  function timezone() {
    try {
      return Intl.DateTimeFormat().resolvedOptions().timeZone || "";
    } catch (e) {
      return "";
    }
  }

  function init() {
    var root = document.querySelector(".invites-show");
    if (!root || root.dataset.ready) {
      return;
    }
    root.dataset.ready = "true";
    var S = strings();
    var key = root.dataset.inviteKey;
    var base = root.dataset.basePath || "";
    var csrf = root.dataset.csrf || "";
    var isLink = root.dataset.inviteLink === "true";

    function request(method, url, data) {
      // jQuery.param for what the page sends: a hash's values under
      // key[name], null empty, a list's items each under key[name][].
      var pairs = [];
      var pair = function (k, v) {
        pairs.push(encodeURIComponent(k) + "=" + encodeURIComponent(v === null ? "" : v));
      };
      Object.keys(data || {}).forEach(function (k) {
        var v = data[k];
        if (v === undefined || v === null) {
          return;
        }
        if (typeof v !== "object") {
          pair(k, v);
          return;
        }
        Object.keys(v).forEach(function (name) {
          if (Array.isArray(v[name])) {
            v[name].forEach(function (item) {
              pair(k + "[" + name + "][]", item);
            });
          } else {
            pair(k + "[" + name + "]", v[name]);
          }
        });
      });
      var body = pairs.join("&");
      // A GET carries its data in the query.
      if (method === "GET" && body) {
        url += "?" + body;
      }
      return fetch(base + url, {
        method: method,
        credentials: "same-origin",
        headers: {
          Accept: "application/json",
          "Content-Type": "application/x-www-form-urlencoded; charset=UTF-8",
          "X-CSRF-Token": csrf,
          "X-Requested-With": "XMLHttpRequest",
        },
        body: method === "GET" ? undefined : body,
      }).then(function (response) {
        return response
          .json()
          .catch(function () {
            return {};
          })
          .then(function (json) {
            return { ok: response.ok, status: response.status, body: json };
          });
      });
    }

    function errorOf(result) {
      var b = result.body || {};
      if (b.message) {
        return b.message;
      }
      if (b.errors && b.errors.length) {
        return b.errors[0];
      }
      if (b.error) {
        return b.error;
      }
      return S.generic_error || "";
    }

    function showSuccess(message) {
      var col = root.querySelector(".invite-form");
      col.className = "invite-success";
      col.innerHTML =
        '<div class="col-form"><div class="success-info"><p>' + message + "</p></div></div>";
    }

    // The controller's submit: PUT /invites/show/:key.json.
    function accept(data, alertEl) {
      data.timezone = timezone();
      return request("PUT", "/invites/show/" + encodeURIComponent(key) + ".json", data).then(
        function (result) {
          var b = result.body || {};
          if (result.ok && b.success) {
            showSuccess(b.message || S.success);
            if (b.redirect_to) {
              window.location.href = b.redirect_to;
            }
          } else if (alertEl) {
            alertEl.textContent = errorOf(result);
            alertEl.hidden = false;
          }
        }
      );
    }

    var acceptButton = root.querySelector(".accept-invitation");
    if (acceptButton) {
      acceptButton.addEventListener("click", function () {
        acceptButton.disabled = true;
        accept({}, root.querySelector(".alert-error")).finally(function () {
          acceptButton.disabled = false;
        });
      });
    }

    var signup = root.querySelector("form.invite-signup");
    if (signup) {
      var passwordInput = signup.querySelector("#new-account-password");
      var mask = signup.querySelector(".toggle-password-mask");
      if (mask && passwordInput) {
        mask.addEventListener("click", function () {
          passwordInput.type = passwordInput.type === "password" ? "text" : "password";
        });
      }
      // userFieldsValidationHelper (static/js/user-fields.js), showing
      // from the start: the components are passed no validation, a field
      // that fails only keeps the button disabled (submitDisabled).
      var submit = signup.querySelector(".invitation-cta__accept");
      var fields = Discourse.userFields(signup, S.user_fields, {
        password: function () {
          return passwordInput ? passwordInput.value : "";
        },
        tips: false,
        changed: submitDisabled,
      });
      fields.visible = true;
      function submitDisabled() {
        submit.disabled = !!fields.validation().failed;
      }
      if (fields.fields.length) {
        submitDisabled();
        if (passwordInput) {
          passwordInput.addEventListener("input", submitDisabled);
        }
        // scrollInputIntoView
        signup.querySelector(".user-fields").addEventListener("focusin", function (event) {
          if (event.target.scrollIntoView) {
            event.target.scrollIntoView({ behavior: "smooth", block: "center" });
          }
        });
      }
      signup.addEventListener("submit", function (event) {
        event.preventDefault();
        if (fields.validation().failed) {
          return;
        }
        var value = function (selector) {
          var el = signup.querySelector(selector);
          return el ? el.value : undefined;
        };
        var data = {
          username: value("#new-account-username"),
          name: value("#new-account-name"),
          password: value("#new-account-password"),
          user_custom_fields: fields.values(),
        };
        if (isLink) {
          data.email = value("#new-account-email");
        } else {
          data.email_token = new URLSearchParams(window.location.search).get("t") || undefined;
        }
        accept(data, signup.querySelector(".alert-error"));
      });
    }

    var form = root.querySelector(".code-login-form");
    if (!form) {
      return;
    }
    var email = form.dataset.email || "";
    var code = "";
    var cooldownTimer = null;

    // showInviteIntroduction is false past the email step; the progress
    // bar moves on.
    function leaveIntroduction(step) {
      ["invited-by", "email-message", "disclaimer", "login-welcome-header"].forEach(function (cls) {
        var el = root.querySelector("." + cls);
        if (el) {
          el.remove();
        }
      });
      var segments = root.querySelectorAll(".signup-progress-bar__segment");
      var steps = Array.prototype.map.call(segments, function (_, i) {
        return i;
      });
      var current = step === "login" ? steps.length - 1 : 1;
      segments.forEach(function (segment, i) {
        segment.className =
          "signup-progress-bar__segment --" +
          (i === current ? "active" : i < current ? "completed" : "incomplete");
      });
    }

    function setError(text) {
      var details = form.querySelector(".code-login-form__signup-details-step");
      if (details) {
        // codeError on the signup details step: a paragraph before its
        // button, apart from the username field's error.
        var p = details.querySelector("p.code-login-form__error");
        if (p) {
          p.remove();
        }
        if (text) {
          p = document.createElement("p");
          p.className = "code-login-form__error";
          p.setAttribute("role", "alert");
          p.textContent = text;
          details.querySelector(".code-login-form__continue-to-site").before(p);
        }
        return;
      }
      var el = form.querySelector(".code-login-form__error");
      if (el) {
        el.textContent = text || "";
        el.hidden = !text;
      }
    }

    function hp() {
      return request("GET", "/session/hp.json").then(function (r) {
        return r.body || {};
      });
    }

    function requestCode() {
      return hp().then(function (pot) {
        return request("POST", "/session/login-code.json", {
          invite_key: key,
          email: email,
          password_confirmation: pot.value,
          challenge: (pot.challenge || "").split("").reverse().join(""),
        });
      });
    }

    function startCooldown() {
      var left = RESEND_COOLDOWN_SECONDS;
      var resend = form.querySelector(".code-login-form__resend");
      if (!resend) {
        return;
      }
      clearInterval(cooldownTimer);
      var label = resend.querySelector(".d-button-label");
      var tick = function () {
        if (left > 0) {
          resend.disabled = true;
          label.textContent = (S.resend_countdown || "").replace("%{count}", left);
          left -= 1;
        } else {
          resend.disabled = false;
          label.textContent = S.resend;
          clearInterval(cooldownTimer);
        }
      };
      tick();
      cooldownTimer = setInterval(tick, 1000);
    }

    function otp() {
      var slots = "";
      for (var i = 0; i < 6; i++) {
        slots +=
          '<div class="d-otp-slot' +
          (i === 0 ? " --is-focused --show-cursor" : " --placeholder") +
          '" data-index="' +
          i +
          '"><span aria-hidden="true">​</span>' +
          (i === 0 ? "" : "-") +
          "</div>";
      }
      return (
        '<div class="d-otp"><div class="d-otp-group">' +
        slots +
        '</div><div class="d-otp-input-wrapper"><input aria-label="' +
        escape(S.otp_label) +
        '" autocapitalize="off" autocomplete="one-time-code" autocorrect="off" class="d-otp-input" data-slot="input-otp" inputmode="numeric" maxlength="6" spellcheck="false" id="code-login-otp-0" autofocus=""></div></div>'
      );
    }

    // An earlier signup's password, never confirmed: gone once the address
    // is shown to be this person's, which they are told first.
    var passwordRemovalConfirmed = false;

    function passwordRemovalStep() {
      clearInterval(cooldownTimer);
      form.innerHTML =
        '<p class="code-login-form__password-removal" role="status">' +
        escape(S.password_removal) +
        '</p><div aria-live="polite" class="code-login-form__error" role="alert"></div>' +
        button("btn-primary code-login-form__confirm-password-removal", S.confirm_password_removal) +
        (isLink ? button("btn-flat code-login-form__change-email", S.use_different_email) : "");
      var confirm = form.querySelector(".code-login-form__confirm-password-removal");
      confirm.focus();
      confirm.addEventListener("click", function () {
        passwordRemovalConfirmed = true;
        setError("");
        confirm.disabled = true;
        verify().finally(function () {
          confirm.disabled = false;
        });
      });
      var change = form.querySelector(".code-login-form__change-email");
      if (change) {
        change.addEventListener("click", function () {
          window.location.reload();
        });
      }
    }

    function codeStep() {
      passwordRemovalConfirmed = false;
      leaveIntroduction("activate");
      form.innerHTML =
        '<input aria-hidden="true" autocomplete="username" class="code-login-form__hidden-email sr-only" name="email" readonly="" tabindex="-1" type="email" value="' +
        escape(email) +
        '"><div class="code-login-form__code-step"><h2 class="code-login-form__title">' +
        escape(S.check_your_email) +
        '</h2><p class="code-login-form__instructions">' +
        (S.code_instructions || "").replace("%{email}", escape(email)) +
        "</p>" +
        otp() +
        '<div aria-live="polite" class="code-login-form__error" role="alert"></div>' +
        button("btn-primary code-login-form__verify", S.verify, "submit") +
        '<div class="code-login-form__actions">' +
        button("btn-flat code-login-form__resend", S.resend) +
        (isLink ? button("btn-flat code-login-form__change-email", S.use_different_email) : "") +
        "</div></div>";
      var input = form.querySelector(".d-otp-input");
      var slots = form.querySelectorAll(".d-otp-slot");
      input.focus();
      input.addEventListener("input", function () {
        code = input.value.replace(/\D/g, "").slice(0, 6);
        input.value = code;
        slots.forEach(function (slot, i) {
          var digit = code[i];
          slot.className = "d-otp-slot" + (digit ? "" : " --placeholder") + (i === code.length ? " --is-focused --show-cursor" : "");
          slot.innerHTML = '<span aria-hidden="true">​</span>' + (digit ? escape(digit) : i === code.length ? "" : "-");
        });
        if (code.length === 6) {
          verify();
        }
      });
      form.querySelector(".code-login-form__verify").addEventListener("click", function () {
        verify();
      });
      form.querySelector(".code-login-form__resend").addEventListener("click", function () {
        requestCode().then(function () {
          var notice = form.querySelector(".code-login-form__notice");
          if (!notice) {
            notice = document.createElement("p");
            notice.className = "code-login-form__notice";
            notice.setAttribute("aria-live", "polite");
            form.querySelector(".code-login-form__error").after(notice);
          }
          notice.textContent = S.code_resent;
          startCooldown();
        });
      });
      var change = form.querySelector(".code-login-form__change-email");
      if (change) {
        change.addEventListener("click", function () {
          window.location.reload();
        });
      }
      startCooldown();
    }

    // The new account's avatar (pendingAvatar): null for the system one,
    // { url } a selectable avatar, { file } an upload, saved once the
    // account exists.
    var pendingAvatar = null;
    var pendingAvatarUrl = null;

    function clearPendingAvatarUrl() {
      if (pendingAvatarUrl) {
        URL.revokeObjectURL(pendingAvatarUrl);
        pendingAvatarUrl = null;
      }
    }

    // allowsImages(false, siteSettings)
    function allowsImages(authorized) {
      return (
        authorized.indexOf("*") !== -1 ||
        authorized
          .toLowerCase()
          .replace(/[\s.]+/g, "")
          .split("|")
          .some(function (ext) {
            return /^(png|webp|jpe?g|gif|svg|ico|heic|heif|avif|jxl)$/.test(ext);
          })
      );
    }

    // #savePendingAvatar: with the new session's token, the upload then
    // its pick, or the selectable avatar's select. Its failure doesn't
    // hold up the account.
    function savePendingAvatar(result) {
      var selection = pendingAvatar;
      var user = result.user;
      if (!selection || !user) {
        return Promise.resolve();
      }
      var path = "/u/" + encodeURIComponent(String(user.username).toLowerCase()) + "/preferences/avatar/";
      return request("GET", "/session/csrf.json")
        .then(function (token) {
          csrf = token.body.csrf;
          if (selection.file && result.can_upload_avatar) {
            var data = new FormData();
            data.append("type", "avatar");
            data.append("user_id", user.id);
            data.append("files[]", selection.file);
            return fetch(base + "/uploads.json", {
              method: "POST",
              credentials: "same-origin",
              headers: { Accept: "application/json", "X-CSRF-Token": csrf, "X-Requested-With": "XMLHttpRequest" },
              body: data,
            })
              .then(function (response) {
                return response.ok ? response.json() : null;
              })
              .then(function (upload) {
                if (upload && upload.id) {
                  return request("PUT", path + "pick", { upload_id: upload.id, type: "custom" });
                }
              });
          } else if (selection.url) {
            return request("PUT", path + "select", { url: selection.url });
          }
        })
        .catch(function () {});
    }

    function signupDetailsStep(details) {
      var suggested = details.username;
      var avatarTemplate = details.avatar_template;
      var selector = S.avatar_selector;
      leaveIntroduction("login");
      form.innerHTML =
        '<input aria-hidden="true" autocomplete="username" class="code-login-form__hidden-email sr-only" name="email" readonly="" tabindex="-1" type="email" value="' +
        escape(email) +
        '"><div class="code-login-form__signup-details-step"><h2 class="code-login-form__title">' +
        escape(S.signup_details_title) +
        '</h2><div class="code-login-form__new-account"><button aria-label="' +
        escape(S.change_avatar) +
        '" class="code-login-form__avatar" title="' +
        escape(S.change_avatar) +
        '" type="button"><span class="code-login-form__avatar-placeholder">' +
        icon("user") +
        '</span><span class="code-login-form__avatar-edit">' +
        icon("pencil") +
        '</span></button><div class="code-login-form__username-field"><label for="code-login-username">' +
        escape(S.username_label) +
        '</label><div class="code-login-form__username-input"><input aria-describedby="code-login-username-instructions code-login-username-error" autocomplete="off" class="code-login-form__new-account-username" id="code-login-username" name="username" placeholder="' +
        escape(S.username_placeholder) +
        '" type="text" value="' +
        escape(suggested || "") +
        '"></div>' +
        (S.username_instructions
          ? '<span class="more-info code-login-form__field-instructions" id="code-login-username-instructions">' +
            escape(S.username_instructions) +
            "</span>"
          : "") +
        '<div aria-live="polite" class="code-login-form__error" id="code-login-username-error" role="alert"></div></div></div>' +
        button("btn-large btn-primary code-login-form__continue-to-site", S.account_ready_continue) +
        "</div>";
      var input = form.querySelector("#code-login-username");
      input.focus();
      var avatarButton = form.querySelector(".code-login-form__avatar");
      // previewAvatarTemplate, at dBoundAvatarTemplate's "huge".
      function drawAvatar() {
        var template =
          pendingAvatarUrl || (pendingAvatar && pendingAvatar.url) || (input.value.trim() ? avatarTemplate : null);
        var shown = avatarButton.querySelector(".avatar, .code-login-form__avatar-placeholder");
        shown.outerHTML = template
          ? Discourse.boundAvatar(template, 144)
          : '<span class="code-login-form__avatar-placeholder">' + icon("user") + "</span>";
      }
      var continueButton = form.querySelector(".code-login-form__continue-to-site");
      var errorEl = form.querySelector("#code-login-username-error");
      var instructions = form.querySelector("#code-login-username-instructions");
      var available = false;
      var checking = false;
      var usernameError = null;
      var checkSeq = 0;
      var debounce = null;
      // The field's error and instructions (showInstructions), the
      // avatar, and continueDisabled.
      function draw() {
        errorEl.textContent = usernameError || "";
        if (usernameError) {
          input.setAttribute("aria-invalid", "true");
        } else {
          input.removeAttribute("aria-invalid");
        }
        if (instructions && usernameError) {
          instructions.remove();
        } else if (instructions && !instructions.isConnected) {
          errorEl.before(instructions);
        }
        input.disabled = verifying;
        avatarButton.disabled = verifying;
        continueButton.disabled = verifying || !available || checking;
        drawAvatar();
      }
      // checkUsernameAvailability: User.checkUsername with the email,
      // an answer behind a newer check or for another name dropped.
      function checkUsernameAvailability() {
        var username = input.value.trim();
        if (!username) {
          available = false;
          usernameError = null;
          draw();
          return;
        }
        var seq = ++checkSeq;
        checking = true;
        draw();
        request("GET", "/u/check_username.json", { username: username, email: email })
          .then(function (r) {
            if (seq !== checkSeq || username !== input.value.trim()) {
              return;
            }
            var result = r.body || {};
            if (!r.ok) {
              available = false;
            } else if (result.available) {
              available = true;
              usernameError = null;
              if (result.avatar_template) {
                avatarTemplate = result.avatar_template;
              }
            } else {
              available = false;
              usernameError =
                (result.errors && result.errors.join(" ")) ||
                (result.suggestion
                  ? (S.username_unavailable || "").replace("%{suggestion}", result.suggestion)
                  : S.username_taken);
            }
          })
          .catch(function () {
            if (seq === checkSeq) {
              available = false;
            }
          })
          .then(function () {
            if (seq === checkSeq && input.isConnected) {
              checking = false;
              draw();
            }
          });
      }
      // verifyCode's username_errors, and its verifying.
      usernameStep = {
        failed: function (errors) {
          usernameError = errors.join(" ");
          available = false;
          draw();
        },
        redraw: function () {
          if (input.isConnected) {
            draw();
          }
        },
      };
      draw();
      // setupSignupDetails: a suggested username is checked.
      if (input.value.trim()) {
        checkUsernameAvailability();
      }
      // usernameChanged
      input.addEventListener("input", function () {
        available = false;
        usernameError = null;
        avatarTemplate = null;
        clearTimeout(debounce);
        debounce = setTimeout(checkUsernameAvailability, 350);
        draw();
      });
      // changeAvatar: AvatarSelectorModal with deferSave.
      avatarButton.addEventListener("click", function () {
        Discourse.avatarSelector({
          deferSave: true,
          avatarTemplate: avatarTemplate,
          canUploadAvatar: !!details.can_upload_avatar && allowsImages(selector.authorized_extensions),
          trustLevel: details.trust_level || 0,
          selection: pendingAvatar,
          onSelect: function (selection) {
            clearPendingAvatarUrl();
            pendingAvatar = selection;
            if (selection && selection.file) {
              pendingAvatarUrl = URL.createObjectURL(selection.file);
            }
            drawAvatar();
          },
          selectable_avatars_mode: selector.selectable_avatars_mode,
          selectable_avatars: selector.selectable_avatars,
          authorized_extensions: selector.authorized_extensions,
          labels: selector.labels,
        });
      });
      // continueAfterSignup
      continueButton.addEventListener("click", function () {
        if (!continueButton.disabled) {
          setError("");
          verify(input.value.trim());
        }
      });
    }

    // The signup details step's username field, once drawn.
    var usernameStep = null;
    var verifying = false;

    function verify(username) {
      if (verifying) {
        return Promise.resolve();
      }
      verifying = true;
      if (usernameStep) {
        usernameStep.redraw();
      }
      return verifyRequest(username).finally(function () {
        verifying = false;
        if (usernameStep) {
          usernameStep.redraw();
        }
      });
    }

    function verifyRequest(username) {
      var data = {
        invite_key: key,
        email: email,
        login_code: code,
        timezone: timezone(),
      };
      if (username !== undefined) {
        data.username = username;
      }
      if (passwordRemovalConfirmed) {
        data.confirm_password_removal = true;
      }
      return request("POST", "/session/login-code/verify.json", data).then(function (result) {
        var b = result.body || {};
        if (b.password_removal_required) {
          passwordRemovalStep();
        } else if (b.username_required) {
          // The step is drawn ready for typing.
          verifying = false;
          signupDetailsStep(b);
        } else if (b.username_errors && b.username_errors.length && usernameStep) {
          usernameStep.failed(b.username_errors);
        } else if (b.success && (b.redirect_url || b.account_created)) {
          return (b.account_created ? savePendingAvatar(b) : Promise.resolve()).then(function () {
            window.location.href = b.redirect_url || base + "/";
          });
        } else {
          setError(errorOf(result));
        }
      });
    }

    var emailForm = form.querySelector("form");
    var continueButton = form.querySelector(".code-login-form__continue");
    var submitEmail = function (event) {
      if (event) {
        event.preventDefault();
      }
      if (isLink) {
        email = (form.querySelector("input[name=email]").value || "").trim();
        if (!email) {
          setError(S.email_required);
          return;
        }
      }
      continueButton.disabled = true;
      requestCode()
        .then(function (result) {
          var b = result.body || {};
          if (result.ok && b.success) {
            codeStep();
          } else {
            setError(errorOf(result));
          }
        })
        .finally(function () {
          if (continueButton.isConnected) {
            continueButton.disabled = false;
          }
        });
    };
    if (emailForm) {
      emailForm.addEventListener("submit", submitEmail);
    } else if (continueButton) {
      continueButton.addEventListener("click", function () {
        submitEmail();
      });
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
  document.addEventListener("htmx:afterSettle", init);
})();
