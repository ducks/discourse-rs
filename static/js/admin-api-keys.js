// The admin API keys pages in the browser: ApiKeyItem's menu (revoke,
// undo revoke), ApiKeysShow (editing the description and the IP access,
// revoke, undo revoke, delete, the scopes' Allowed URLs modal) and
// ApiKeysNew (the single user's EmailGroupUserChooser, the granular
// scopes' table, the expiry, ApiKeyIpFields, the required description
// and scope checks, then the generated key with its copy button). A
// restore or a key that needs the admin's second factor goes to its
// challenge (handleApiKeyError). IpAddressList is a textarea here, an
// entry a line. A change the page shows otherwise loads it again.
(function () {
  "use strict";

  if (!Discourse.once("admin-api-keys")) {
    return;
  }

  var ui = Discourse.adminUi;
  var t = ui.t;

  function page() {
    return document.querySelector(".admin-contents.admin-api-keys");
  }

  function escapeHtml(s) {
    return String(s == null ? "" : s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function reload() {
    location.reload();
  }

  function keyPath(id) {
    return "/admin/api/keys/" + encodeURIComponent(id);
  }

  // ApiKeyItem's DMenu.
  ui.menus(function (trigger, content, menu) {
    var row = trigger.closest("[data-api-key-id]");
    if (!row) {
      return;
    }
    content.addEventListener("click", function (event) {
      var button = event.target.closest("button");
      if (!button) {
        return;
      }
      var revoke = button.classList.contains("api-key-item__revoke");
      // A restore that needs a second factor comes back to the list as
      // it is filtered.
      var request = revoke
        ? ui.ajax("POST", keyPath(row.dataset.apiKeyId) + "/revoke")
        : ui.ajax("POST", keyPath(row.dataset.apiKeyId) + "/undo-revoke", {
            json: { return_to: "list", filters: currentFilters() },
          });
      request
        .then(function () {
          if (menu && menu.close) {
            menu.close();
          }
          reload();
        })
        .catch(revoke ? ui.failed : failed);
    });
  });

  // handleApiKeyError: a second factor challenge goes to its page, else
  // the error's alert.
  function failed(error) {
    var nonce = error && error.json && error.json.second_factor_challenge_nonce;
    if (nonce) {
      window.location.href = ui.base() + "/session/2fa?nonce=" + encodeURIComponent(nonce);
      return;
    }
    ui.failed(error);
  }

  // normalizeApiKeyFilters over the page's query.
  function currentFilters() {
    var params = new URLSearchParams(window.location.search);
    var filters = {};
    ["username", "created_by_id", "created_from", "created_through"].forEach(function (name) {
      var value = (params.get(name) || "").trim();
      if (value) {
        filters[name] = value;
      }
    });
    if ((params.get("uses_default") || "").trim() === "true") {
      filters.uses_default = "true";
    }
    return filters;
  }

  // lib/ip-address-list.js
  var MAX_IP_ENTRIES = 100;

  function splitIpEntries(raw) {
    return (raw || "").split(/[,|\s]+/).filter(Boolean);
  }

  function isValidIpAddress(entry) {
    var match = /^([0-9a-f:.]+)(?:\/(0|[1-9]\d{0,2}))?$/i.exec(entry);
    if (!match) {
      return false;
    }
    var address = match[1];
    var prefix = Number(match[2] || 0);
    if (address.indexOf(":") !== -1) {
      try {
        new URL("http://[" + address + "]/");
      } catch (_) {
        return false;
      }
      return prefix <= 128;
    }
    var octets = address.split(".");
    return (
      prefix <= 32 &&
      octets.length === 4 &&
      octets.every(function (part) {
        return /^(0|[1-9]\d{0,2})$/.test(part) && Number(part) <= 255;
      })
    );
  }

  function validateIpList(entries) {
    if (!entries.length) {
      return t("admin.api.ip.required");
    }
    if (entries.length > MAX_IP_ENTRIES) {
      return t("admin.site_settings.ip_address_list.too_many", { max: MAX_IP_ENTRIES });
    }
    for (var i = 0; i < entries.length; i++) {
      if (!isValidIpAddress(entries[i])) {
        return t("admin.site_settings.ip_address_list.invalid_entry", { entry: entries[i].slice(0, 64) });
      }
    }
    return null;
  }

  // lib/api-key-ips.js
  function ipFormData(entries, invalid) {
    var ipAddresses = entries.filter(function (ip) {
      return ip !== "default";
    });
    var inherits = entries.indexOf("default") !== -1;
    var ipMode;
    if (ipAddresses.length || invalid) {
      ipMode = inherits ? "extend" : "only";
    } else {
      ipMode = inherits ? "site" : "block";
    }
    return { ipMode: ipMode, ipAddresses: ipAddresses };
  }

  function includesSiteDefault(mode) {
    return mode === "site" || mode === "extend";
  }

  function includesCustomIps(mode) {
    return mode === "only" || mode === "extend";
  }

  function allowedIpsFor(data, defaults) {
    defaults = defaults || ["default"];
    var ips = includesCustomIps(data.ipMode) ? data.ipAddresses : [];
    return includesSiteDefault(data.ipMode) ? ips.concat(defaults) : ips.slice();
  }

  function allowsAnyIp(entries) {
    var all = (entries || []).filter(function (ip) {
      return /\/0$/.test(ip) && isValidIpAddress(ip);
    });
    return (
      all.some(function (ip) {
        return ip.indexOf(":") !== -1;
      }) &&
      all.some(function (ip) {
        return ip.indexOf(":") === -1;
      })
    );
  }

  function ipAccess(data, defaults) {
    var effective = allowedIpsFor(data, defaults || []);
    if (!effective.length) {
      return "blocked";
    }
    return allowsAnyIp(effective) ? "any" : "restricted";
  }

  // ApiKeyIpSummary
  function ipRanges(ips) {
    var ranges = escapeHtml(ips.join(", "));
    if (allowsAnyIp(ips)) {
      return escapeHtml(t("admin.api.ip.any")) + ' <span title="' + ranges + '">' + ui.icon("circle-info") + "</span>";
    }
    if (ips.length > 3) {
      var label = t(ips.length === 1 ? "admin.api.ip.entries.one" : "admin.api.ip.entries.other", {
        count: ips.length,
      });
      return "<details><summary>" + escapeHtml(label) + "</summary>" + ranges + "</details>";
    }
    return ranges;
  }

  function ipWarning(icon, text) {
    return '<span class="api-key-ip-summary__warning">' + ui.icon(icon) + escapeHtml(text) + "</span>";
  }

  function ipSummary(policy, opts) {
    var defaults = opts.defaults || [];
    var out = '<div class="api-key-ip-summary">';
    if (opts.invalid) {
      out += ipWarning("triangle-exclamation", t("admin.api.ip.invalid"));
    } else if (policy.ipMode === "block") {
      out += ipWarning("ban", t("admin.api.ip.blocked"));
    } else {
      if (!opts.draft && policy.ipAddresses.length) {
        out += '<div class="api-key-ip-summary__own">' + ipRanges(policy.ipAddresses) + "</div>";
      }
      if (includesSiteDefault(policy.ipMode)) {
        out += '<div class="api-key-ip-summary__default">';
        if (policy.ipMode === "extend" && allowsAnyIp(defaults)) {
          out += ipWarning("triangle-exclamation", t("admin.api.ip.unrestricted_default"));
        } else if (defaults.length) {
          if (!(opts.draft && policy.ipMode === "site")) {
            out += escapeHtml(t("admin.api.ip.default_label")) + " ";
          }
          out += ipRanges(defaults);
        } else {
          var reason = opts.defaultInvalid ? "invalid" : "empty";
          var effect = policy.ipMode === "extend" ? "own_only" : "blocked";
          out += ipWarning("triangle-exclamation", t("admin.api.ip.default_" + reason + "_" + effect));
        }
        if (!opts.generated) {
          out +=
            '<a class="api-key-ip-summary__link" href="' +
            ui.base() +
            '/admin/api/keys/settings?filter=api_key_default_allowed_ips">' +
            escapeHtml(t("admin.api.ip.edit_default")) +
            "</a>";
        }
        out += "</div>";
        if (
          policy.ipMode === "extend" &&
          !allowsAnyIp(defaults) &&
          !allowsAnyIp(policy.ipAddresses) &&
          ipAccess(policy, defaults) === "any"
        ) {
          out += ipWarning("triangle-exclamation", t("admin.api.ip.combined_any"));
        }
      }
    }
    return out + "</div>";
  }

  function fieldOf(root, name) {
    return root.querySelector('.form-kit__field[data-name="' + name + '"]');
  }

  // ApiKeyIpFields: the summary for the modes that include the site
  // default, the addresses for those with their own.
  function ipPolicy(fields) {
    var textarea = fields.querySelector('textarea[name="ipAddresses"]');
    return {
      ipMode: fields.querySelector('select[name="ipMode"]').value,
      ipAddresses: textarea ? splitIpEntries(textarea.value) : JSON.parse(fields.dataset.ipAddresses || "[]"),
    };
  }

  function syncIpFields(fields) {
    var policy = ipPolicy(fields);
    var defaults = JSON.parse(fields.dataset.defaultAllowedIps || "[]");
    var existing = fields.querySelector(":scope > .api-key-ip-summary");
    if (existing) {
      existing.remove();
    }
    var modeField = fieldOf(fields, "ipMode");
    if (includesSiteDefault(policy.ipMode)) {
      modeField.insertAdjacentHTML(
        "afterend",
        ipSummary(policy, {
          defaults: defaults,
          defaultInvalid: fields.dataset.defaultAllowedIpsInvalid === "true",
          draft: true,
        })
      );
    }
    var addresses = fieldOf(fields, "ipAddresses");
    var warning = fields.querySelector(".api-key-ip-fields__unrestricted");
    if (includesCustomIps(policy.ipMode)) {
      if (!addresses) {
        var node = fields.querySelector("template.api-key-ip-fields__addresses").content.firstElementChild.cloneNode(true);
        node.querySelector("textarea").value = (JSON.parse(fields.dataset.ipAddresses || "[]") || []).join("\n");
        fields.querySelector("template.api-key-ip-fields__addresses").before(node);
        addresses = node;
      }
      var unrestricted = allowsAnyIp(splitIpEntries(addresses.querySelector("textarea").value));
      if (unrestricted && !warning) {
        addresses.insertAdjacentHTML(
          "afterend",
          '<div class="form-kit__alert alert alert-warning api-key-ip-fields__unrestricted">' +
            ui.icon("triangle-exclamation") +
            ' <span class="form-kit__alert-message">' +
            escapeHtml(t("admin.api.ip.unrestricted_entries")) +
            "</span></div>"
        );
      } else if (!unrestricted && warning) {
        warning.remove();
      }
    } else {
      if (addresses) {
        fields.dataset.ipAddresses = JSON.stringify(splitIpEntries(addresses.querySelector("textarea").value));
        addresses.remove();
      }
      if (warning) {
        warning.remove();
      }
    }
  }

  // The addresses' validation: Err's message, or null.
  function validateIpFields(fields) {
    var policy = ipPolicy(fields);
    var addresses = fieldOf(fields, "ipAddresses");
    if (!addresses) {
      return true;
    }
    var message = includesCustomIps(policy.ipMode) ? validateIpList(policy.ipAddresses) : null;
    setError(addresses, message);
    return !message;
  }
  // ApiKeyUrlsModal
  function showUrls(urls) {
    Discourse.modal.show({
      title: t("admin.api.scopes.allowed_urls"),
      body: function (body) {
        body.innerHTML =
          "<div><ul>" +
          urls
            .map(function (url) {
              return "<li><code>" + escapeHtml(url) + "</code></li>";
            })
            .join("") +
          "</ul></div>";
      },
    });
  }

  function button(cls, label) {
    return (
      '<button class="btn ' + cls + '" type="button"><span class="d-button-label">' +
      escapeHtml(label) +
      "</span></button>"
    );
  }

  // ApiKeysShow's description: the input with Save and Cancel.
  function editDescription(show) {
    var row = show.querySelector(".api-key-show__edit-description").closest(".input-area");
    var span = row.querySelector(":scope > span");
    var controls = row.querySelector(".controls");
    var original = { span: span.outerHTML, controls: controls.innerHTML };
    var current = span.dataset.description !== undefined ? span.dataset.description : span.textContent;
    var input = document.createElement("input");
    input.maxLength = 255;
    input.name = "description";
    input.placeholder = t("admin.api.description_placeholder");
    input.type = "text";
    input.value = show.dataset.description !== undefined ? show.dataset.description : current;
    span.replaceWith(input);
    controls.innerHTML =
      button("btn-default api-key-show__save-description", t("admin.api_keys.save")) +
      button("btn-default api-key-show__cancel-description", t("admin.api_keys.cancel"));
    controls.querySelector(".api-key-show__save-description").addEventListener("click", function () {
      ui.ajax("PUT", keyPath(show.dataset.apiKeyId), { json: { key: { description: input.value } } })
        .then(reload)
        .catch(ui.failed);
    });
    controls.querySelector(".api-key-show__cancel-description").addEventListener("click", function () {
      input.outerHTML = original.span;
      controls.innerHTML = original.controls;
    });
    input.focus();
  }

  // ApiKeysNew's EXPIRY_PRESETS, in months.
  var EXPIRY_PRESETS = { one_month: 1, three_months: 3, six_months: 6, one_year: 12 };

  function presetDate(expiry) {
    var months = EXPIRY_PRESETS[expiry];
    if (!months) {
      return null;
    }
    var date = new Date();
    var day = date.getDate();
    date.setMonth(date.getMonth() + months);
    // moment's add clamps to the month's last day.
    if (date.getDate() !== day) {
      date.setDate(0);
    }
    return date;
  }

  // moment's "lll" in the browser's zone.
  function formatLll(date) {
    return date.toLocaleString(document.documentElement.lang || undefined, {
      month: "short",
      day: "numeric",
      year: "numeric",
      hour: "numeric",
      minute: "2-digit",
    });
  }

  // The Expires field: the preset's date as its help text, the custom
  // date's field or the never warning after it.
  function syncExpiry(form) {
    var field = fieldOf(form, "expiry");
    var expiry = field.querySelector('select[name="expiry"]').value;
    var help = field.querySelector(".form-kit__container-help-text");
    var date = presetDate(expiry);
    if (date) {
      if (!help) {
        field
          .querySelector(".form-kit__container-content")
          .insertAdjacentHTML("beforeend", '<p class="form-kit-text form-kit__container-help-text"></p>');
        help = field.querySelector(".form-kit__container-help-text");
      }
      help.removeAttribute("data-tz-text");
      help.textContent = t("admin.api.expiry.until", { date: formatLll(date) });
    } else if (help) {
      help.remove();
    }
    var custom = fieldOf(form, "expires_at");
    var warning = form.querySelector(".api-keys-new__never");
    if (expiry === "custom" && !custom) {
      var node = form.querySelector("template.api-keys-new__expires-at").content.firstElementChild.cloneNode(true);
      var description = node.querySelector(".form-kit__container-description");
      if (description) {
        description.textContent = t("admin.api.expiry.timezone", {
          zone: Intl.DateTimeFormat().resolvedOptions().timeZone,
        });
      }
      field.after(node);
    } else if (expiry !== "custom" && custom) {
      custom.remove();
    }
    if (expiry === "never" && !warning) {
      var alert = form.querySelector("template.api-keys-new__never-warning").content.firstElementChild.cloneNode(true);
      alert.classList.add("api-keys-new__never");
      (fieldOf(form, "expires_at") || field).after(alert);
    } else if (expiry !== "never" && warning) {
      warning.remove();
    }
  }

  // #expiresAt: the custom date or the preset's, as ISO 8601; null for
  // never. Err (undefined) when a custom date is not in the future.
  function expiresAt(form) {
    var expiry = form.querySelector('select[name="expiry"]').value;
    if (expiry === "custom") {
      var input = form.querySelector('input[name="expires_at"]');
      var date = new Date(input.value);
      var future = input.value && date > new Date();
      setError(fieldOf(form, "expires_at"), future ? null : t("admin.api.expiry.future"));
      return future ? date.toISOString() : undefined;
    }
    var preset = presetDate(expiry);
    return preset ? preset.toISOString() : null;
  }

  // ApiKeysShow's IP access: the summary swapped for ApiKeyIpFields with
  // Block all requests among the modes, saved when changed (confirming a
  // change that blocks, opens up or drops the key's own entries).
  function editIps(show) {
    var row = show.querySelector(".api-key-show__allowed-ips-row .input-area");
    var original = row.innerHTML;
    var entries = JSON.parse(show.dataset.allowedIps || "[]");
    var invalid = show.dataset.allowedIpsInvalid === "true";
    var defaults = JSON.parse(show.dataset.defaultAllowedIps || "[]");
    var initial = ipFormData(entries, invalid);
    var modes = ["site", "only", "extend", "block"]
      .map(function (m) {
        return (
          '<option class="d-native-select__option form-kit__control-option"' +
          (m === initial.ipMode ? " selected" : "") +
          ' value="' +
          m +
          '">' +
          escapeHtml(t("admin.api.ip." + m)) +
          "</option>"
        );
      })
      .join("");
    row.innerHTML =
      '<form class="form-kit api-key-show__ip-form" novalidate><div class="api-key-ip-fields">' +
      (invalid
        ? '<div class="form-kit__alert alert alert-warning">' +
          ui.icon("triangle-exclamation") +
          ' <span class="form-kit__alert-message">' +
          escapeHtml(t("admin.api.ip.repair")) +
          "</span></div>"
        : "") +
      '<div class="form-kit__container form-kit__field form-kit__field-select --large" data-name="ipMode"><div class="form-kit__container-content"><select aria-label="' +
      escapeHtml(t("admin.api.ip.title")) +
      '" class="d-native-select form-kit__control-select" name="ipMode">' +
      modes +
      '</select></div></div><template class="api-key-ip-fields__addresses"><div class="form-kit__container form-kit__field form-kit__field-custom --full" data-name="ipAddresses"><label class="form-kit__container-title"><span>' +
      escapeHtml(t("admin.api.allowed_ips")) +
      '</span></label><div class="form-kit__container-content"><div class="form-kit__control-custom"><div class="ip-address-list"><textarea class="form-kit__control-textarea" name="ipAddresses"></textarea></div></div></div></div></template></div><div class="form-kit__actions form-kit__section">' +
      '<button class="btn btn-primary form-kit__button" type="submit"><span class="d-button-label">' +
      escapeHtml(t("admin.api_keys.save")) +
      "</span></button>" +
      button("btn-default form-kit__button api-key-show__cancel-ips", t("admin.api_keys.cancel")) +
      "</div></form>";
    var fields = row.querySelector(".api-key-ip-fields");
    fields.dataset.defaultAllowedIps = JSON.stringify(defaults);
    fields.dataset.defaultAllowedIpsInvalid = show.dataset.defaultAllowedIpsInvalid;
    fields.dataset.ipAddresses = JSON.stringify(initial.ipAddresses);
    syncIpFields(fields);
    var form = row.querySelector("form");
    var submitButton = form.querySelector('button[type="submit"]');
    function unchanged() {
      var data = ipPolicy(fields);
      return (
        data.ipMode === initial.ipMode &&
        JSON.stringify(allowedIpsFor(data)) === JSON.stringify(allowedIpsFor(initial))
      );
    }
    function refresh() {
      submitButton.disabled = unchanged();
    }
    refresh();
    form.addEventListener("change", function (event) {
      if (event.target.name === "ipMode") {
        syncIpFields(fields);
      }
      refresh();
    });
    form.addEventListener("input", function () {
      syncIpFields(fields);
      refresh();
    });
    form.querySelector(".api-key-show__cancel-ips").addEventListener("click", function () {
      row.innerHTML = original;
    });
    // Sent from the document's submit listener, ahead of the boost's.
    form._apiKeySubmit = function () {
      if (unchanged() || !validateIpFields(fields)) {
        return;
      }
      var data = ipPolicy(fields);
      var access = ipAccess(data, defaults);
      var previous = invalid ? "blocked" : ipAccess(initial, defaults);
      var confirmation = null;
      if (access === "blocked" || (access === "any" && previous !== "any")) {
        confirmation = access;
      } else if (data.ipMode === "site" && initial.ipAddresses.length) {
        confirmation = "site";
      }
      function save() {
        submitButton.disabled = true;
        ui.ajax("PUT", keyPath(show.dataset.apiKeyId), { json: { key: { allowed_ips: allowedIpsFor(data) } } })
          .then(function () {
            if (ui.toast) {
              ui.toast(t("admin.api.ip.saved"));
            }
            reload();
          })
          .catch(function (error) {
            submitButton.disabled = false;
            ui.failed(error);
          });
      }
      if (confirmation) {
        Discourse.dialog.confirm({
          message: t("admin.api.ip.confirm_" + confirmation),
          confirmLabel: t("admin.api.ip.save_" + confirmation),
          confirmClass: "btn-danger",
          didConfirm: save,
        });
      } else {
        save();
      }
    };
  }
  // ApiKeysNew: the form's state as FormKit keeps it.
  function form() {
    return document.querySelector(".admin-contents.admin-api-keys.new form.form-kit");
  }

  function fieldAfter(form, name, template) {
    var existing = form.querySelector('.form-kit__field[data-name="' + name + '"]');
    return { existing: existing, template: form.querySelector(template) };
  }

  function syncUserField(form) {
    var mode = form.querySelector('select[name="user_mode"]').value;
    var f = fieldAfter(form, "user", "template.api-keys-new__user-field");
    if (mode === "single" && !f.existing) {
      var node = f.template.content.firstElementChild.cloneNode(true);
      form.querySelector('.form-kit__field[data-name="user_mode"]').after(node);
    } else if (mode !== "single" && f.existing) {
      f.existing.remove();
    }
  }

  function syncScopes(form) {
    var mode = form.querySelector('select[name="scope_mode"]').value;
    var existing = form.querySelector(".scopes-title");
    var template = form.querySelector("template.api-keys-new__scopes");
    if (mode === "granular" && !existing) {
      var nodes = template.content.cloneNode(true);
      // form.Object and each resource's Collection around the rows.
      var tbody = nodes.querySelector("tbody");
      var object = document.createElement("div");
      object.className = "form-kit__object scopes-table__object";
      var collection = null;
      Array.prototype.slice.call(tbody.children).forEach(function (row) {
        if (row.classList.contains("scope-resource-name")) {
          object.appendChild(row);
          collection = document.createElement("div");
          collection.className = "form-kit__collection";
          object.appendChild(collection);
        } else if (collection) {
          collection.appendChild(row);
        }
      });
      tbody.appendChild(object);
      form.querySelector(".form-kit__actions").before(nodes);
    } else if (mode !== "granular" && existing) {
      var p = existing.nextElementSibling;
      var table = p && p.nextElementSibling;
      existing.remove();
      if (p) {
        p.remove();
      }
      if (table) {
        table.remove();
      }
    }
  }

  function selectedScopes(form) {
    var scopes = [];
    form.querySelectorAll("tr[data-scope-id]").forEach(function (row) {
      var box = row.querySelector(".form-kit__control-checkbox");
      if (!box || !box.checked) {
        return;
      }
      var parts = row.dataset.scopeId.split(":");
      var scope = { scope_id: row.dataset.scopeId, key: parts[1], name: parts[1], params: [] };
      row.querySelectorAll("td:last-child .form-kit__control-input").forEach(function (input) {
        var name = input.name.split(".").pop();
        scope.params.push(name);
        if (input.value) {
          scope[name] = input.value;
        }
      });
      scopes.push(scope);
    });
    return scopes;
  }

  // FKErrors under a field.
  function setError(field, message) {
    var content = field.querySelector(".form-kit__container-content");
    var meta = content.querySelector(".form-kit__meta");
    if (meta) {
      meta.remove();
    }
    field.classList.toggle("has-error", !!message);
    if (message) {
      content.insertAdjacentHTML(
        "beforeend",
        '<div class="form-kit__meta"><p aria-live="assertive" class="form-kit__errors"><span>' +
          ui.icon("triangle-exclamation") +
          " " +
          escapeHtml(message) +
          "</span></p></div>"
      );
    }
  }

  function submit(form) {
    var description = form.querySelector('input[name="description"]');
    var userMode = form.querySelector('select[name="user_mode"]').value;
    var scopeMode = form.querySelector('select[name="scope_mode"]').value;
    var valid = true;
    var required = t("form_kit.errors.required");
    setError(description.closest(".form-kit__field"), description.value.trim() ? null : required);
    valid = valid && !!description.value.trim();
    var payload = { description: description.value, scope_mode: scopeMode };
    if (userMode === "single") {
      var chooser = form.querySelector(".email-group-user-chooser");
      var username = chooser && chooser.dataset.value;
      setError(chooser.closest(".form-kit__field"), username ? null : required);
      valid = valid && !!username;
      payload.username = username;
    }
    var scopes = [];
    if (scopeMode === "granular") {
      scopes = selectedScopes(form);
      if (!scopes.length) {
        Discourse.dialog.alert({
          title: t("admin.api.scopes.title"),
          message: t("admin.api.scopes.one_or_more"),
        });
        valid = false;
      }
      payload.scopes = scopes;
    } else if (scopeMode === "read_only") {
      payload.scopes = [{ scope_id: "global:read", key: "read", name: "read", params: [] }];
    }
    var expires = expiresAt(form);
    valid = valid && expires !== undefined;
    var fields = form.querySelector(".api-key-ip-fields");
    valid = validateIpFields(fields) && valid;
    if (!valid) {
      return;
    }
    var policy = ipPolicy(fields);
    payload.expires_at = expires;
    payload.allowed_ips = allowedIpsFor(policy);
    function send() {
      ui.ajax("POST", "/admin/api/keys", { json: { key: payload } })
        .then(function (result) {
          showGenerated(form, result.key.key, {
            description: description.value,
            scopeMode: scopeMode,
            scopes: scopeMode === "granular" ? scopes : null,
            key: result.key,
          });
        })
        .catch(failed);
    }
    // The site default blocks everything: confirm a key that relies on it.
    var defaults = JSON.parse(fields.dataset.defaultAllowedIps || "[]");
    if (policy.ipMode === "site" && !defaults.length) {
      Discourse.dialog.confirm({
        message: t("admin.api.ip.confirm_create_blocked"),
        confirmLabel: t("admin.api.ip.create_blocked"),
        didConfirm: send,
      });
    } else {
      send();
    }
  }

  // The generated key in place of the form.
  function showGenerated(form, key, data) {
    var rows = "";
    if (data.description) {
      rows +=
        '<div class="generated-api-key__detail-row"><span class="generated-api-key__label">' +
        escapeHtml(t("admin.api.description")) +
        "</span><span>" +
        escapeHtml(data.description) +
        "</span></div>";
    }
    rows +=
      '<div class="generated-api-key__detail-row"><span class="generated-api-key__label">' +
      escapeHtml(t("admin.api.scope_mode")) +
      "</span><span>" +
      escapeHtml(t("admin.api.scopes." + data.scopeMode)) +
      "</span></div>";
    var key_ = data.key || {};
    rows +=
      '<div class="generated-api-key__detail-row"><span class="generated-api-key__label">' +
      escapeHtml(t("admin.api.expires")) +
      "</span><span>" +
      escapeHtml(key_.expires_at ? formatLll(new Date(key_.expires_at)) : t("admin.api.never_expires")) +
      "</span></div>";
    if (key_.allowed_ips !== undefined) {
      rows +=
        '<div class="generated-api-key__detail-row"><span class="generated-api-key__label">' +
        escapeHtml(t("admin.api.ip.title")) +
        "</span>" +
        ipSummary(ipFormData(key_.allowed_ips, key_.allowed_ips_invalid), {
          defaults: key_.default_allowed_ips,
          defaultInvalid: key_.default_allowed_ips_invalid,
          invalid: key_.allowed_ips_invalid,
          generated: true,
        }) +
        "</div>";
    }
    if (data.scopes) {
      rows +=
        '<div class="generated-api-key__detail-row"><span class="generated-api-key__label">' +
        escapeHtml(t("admin.api.scopes.title")) +
        '</span><span class="generated-api-key__scope-badges">' +
        data.scopes
          .map(function (scope) {
            var params = scope.params
              .filter(function (p) {
                return scope[p];
              })
              .map(function (p) {
                return (
                  '<span class="generated-api-key__scope-param">(' +
                  escapeHtml(p) +
                  ": " +
                  escapeHtml(scope[p]) +
                  ")</span>"
                );
              })
              .join("");
            return '<span class="generated-api-key__scope-badge">' + escapeHtml(scope.scope_id) + params + "</span>";
          })
          .join("") +
        "</span></div>";
    }
    var card = form.closest(".admin-config-area-card");
    card.innerHTML =
      '<div class="generated-api-key-container"><div class="alert alert-warning">' +
      ui.icon("triangle-exclamation") +
      "<span>" +
      escapeHtml(t("admin.api.not_shown_again")) +
      '</span></div><div class="generated-api-key__details">' +
      rows +
      '</div><div class="generated-api-key__key-row"><code class="generated-api-key">' +
      escapeHtml(key) +
      '</code><button class="btn btn-icon-text btn-default generated-api-key__copy-btn" type="button">' +
      ui.icon("copy") +
      '<span class="d-button-label">' +
      escapeHtml(t("admin.api_keys.copy_key")) +
      '</span></button></div><button class="btn btn-default continue" type="button" data-href="/admin/api/keys"><span class="d-button-label">' +
      escapeHtml(t("admin.api_keys.continue")) +
      "</span></button></div>";
    card.querySelector(".generated-api-key__copy-btn").addEventListener("click", function () {
      navigator.clipboard.writeText(key).then(function () {
        if (ui.toast) {
          ui.toast(t("admin.api_keys.key_copied_to_clipboard"));
        }
      });
    });
  }

  document.addEventListener("click", function (event) {
    var root = page();
    if (!root) {
      return;
    }
    var urls = event.target.closest("button[data-urls]");
    if (urls) {
      try {
        showUrls(JSON.parse(urls.dataset.urls));
      } catch (_) {
        showUrls([]);
      }
      return;
    }
    var show = event.target.closest(".api-key-show");
    if (show) {
      var id = show.dataset.apiKeyId;
      if (event.target.closest(".api-key-show__edit-description")) {
        editDescription(show);
      } else if (event.target.closest(".api-key-show__revoke")) {
        ui.ajax("POST", keyPath(id) + "/revoke").then(reload).catch(ui.failed);
      } else if (event.target.closest(".api-key-show__undo-revoke")) {
        ui.ajax("POST", keyPath(id) + "/undo-revoke").then(reload).catch(failed);
      } else if (event.target.closest(".api-key-show__edit-ips")) {
        editIps(show);
      } else if (event.target.closest(".api-key-show__delete")) {
        ui.ajax("DELETE", keyPath(id))
          .then(function () {
            window.location = ui.base() + "/admin/api/keys";
          })
          .catch(ui.failed);
      }
      return;
    }
  });

  document.addEventListener("change", function (event) {
    var f = form();
    if (!f || !f.contains(event.target)) {
      return;
    }
    if (event.target.name === "user_mode") {
      syncUserField(f);
    } else if (event.target.name === "scope_mode") {
      syncScopes(f);
    } else if (event.target.name === "expiry") {
      syncExpiry(f);
    } else if (event.target.name === "ipMode") {
      syncIpFields(f.querySelector(".api-key-ip-fields"));
    }
  });

  // The unrestricted entries' warning follows the addresses as typed.
  document.addEventListener("input", function (event) {
    var f = form();
    if (f && event.target.name === "ipAddresses" && f.contains(event.target)) {
      syncIpFields(f.querySelector(".api-key-ip-fields"));
    }
  });

  // Before the boost's own listener on the form: the form is FormKit's,
  // never sent as it stands.
  document.addEventListener(
    "submit",
    function (event) {
      var ips = event.target.closest(".api-key-show__ip-form");
      if (ips) {
        event.preventDefault();
        event.stopImmediatePropagation();
        if (ips._apiKeySubmit) {
          ips._apiKeySubmit();
        }
        return;
      }
      var f = event.target.closest(".admin-contents.admin-api-keys.new form.form-kit");
      if (f) {
        event.preventDefault();
        event.stopImmediatePropagation();
        submit(f);
      }
    },
    true
  );

  Discourse.onPage(function () {
    if (page()) {
      ui.strings("admin-api-keys-strings");
    }
  });
})();
