// DModal (ui-kit/d-modal.gts) as the modal service shows it, for the
// decorators' fullscreen views:
//
//   Discourse.modal.show({ className, title, body: fn(bodyEl, close),
//                          footer: fn(footerEl, close), onClose,
//                          hideHeader, ariaLabel, attributes, subtitle,
//                          headerPrimaryAction: fn(el, close),
//                          headerBelowTitle: fn() -> element })
//       renders the modal into .modal-container (ModalContainer, the
//       application template's, inside .discourse-root) with html.modal-open,
//       and returns its close function. body fills .d-modal__body, footer
//       a .d-modal__footer after it (the <:footer> block); onClose runs
//       once it is gone. A modal shown while one is open replaces it.
//       beforeClose, when given, runs as the modal is asked to close (the
//       close button, Escape, the backdrop, the returned function) and
//       keeps it open by answering false. It is told "click-outside" for
//       the backdrop (CLOSE_INITIATED_BY_CLICK_OUTSIDE). headerPrimaryAction fills the
//       header's .d-modal__primary-action (<:headerPrimaryAction>), which
//       DModal draws only in the mobile view, its cancel button then in
//       the close button's stead. headerBelowTitle's element goes after
//       the title (<:headerBelowTitle>, PollBreakdownModal's tabs). bodyClass
//       joins .d-modal__body's class (@bodyClass); autofocus "close"
//       focuses the close button on open (@autofocus="close") instead of
//       an [autofocus] element or the body. Menus opened from the dialog
//       render in its .d-modal__float-outlet (pass it as float.js's outlet).
//
// Dismissable as DModal is when given @closeModal: the close button,
// Escape and a click on the backdrop close it, after the exit animation.
(function () {
  "use strict";

  var Discourse = (window.Discourse = window.Discourse || {});
  if (Discourse.modal) {
    return;
  }

  var FOCUSABLE =
    'a[href], button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

  var active = null;

  function container() {
    var el = document.querySelector(".modal-container");
    if (!el) {
      el = document.createElement("div");
      el.className = "modal-container";
      (document.querySelector(".discourse-root") || document.body).appendChild(el);
    }
    return el;
  }

  // waitForAnimationEnd: resolves at once when nothing animates.
  function animationEnd(el) {
    return new Promise(function (resolve) {
      var animations = el.getAnimations ? el.getAnimations() : [];
      if (!animations.length) {
        resolve();
        return;
      }
      Promise.all(
        animations.map(function (a) {
          return a.finished.catch(function () {});
        })
      ).then(function () {
        resolve();
      });
    });
  }

  function show(opts) {
    if (active) {
      active.remove();
    }
    var t = Discourse.cooked ? Discourse.cooked.t : function (k) { return k; };
    var icon = Discourse.cooked ? Discourse.cooked.icon : function () { return ""; };

    var modal = document.createElement("div");
    if (opts.ariaLabel) {
      modal.setAttribute("aria-label", opts.ariaLabel);
    } else if (!opts.hideHeader) {
      modal.setAttribute("aria-labelledby", "discourse-modal-title");
    }
    modal.setAttribute("aria-modal", "true");
    modal.className = "modal d-modal" + (opts.className ? " " + opts.className : "");
    modal.setAttribute("data-keyboard", "false");
    modal.setAttribute("role", "dialog");
    Object.keys(opts.attributes || {}).forEach(function (name) {
      modal.setAttribute(name, opts.attributes[name]);
    });
    // @hideHeader leaves out the title and the close button.
    modal.innerHTML =
      '<div class="d-modal__container">' +
      (opts.hideHeader
        ? ""
        : '<div class="d-modal__header">' +
          '<div class="d-modal__title"><h1 class="d-modal__title-text" id="discourse-modal-title"></h1></div>' +
          '<button class="btn no-text btn-icon btn-transparent modal-close" type="button">' +
          icon("xmark") +
          '<span aria-hidden="true">&#8203;</span></button></div>') +
      '<div class="d-modal__body" tabindex="-1"></div>' +
      '<span class="d-modal__focus-end sr-only" tabindex="0"></span></div>' +
      '<div class="d-modal__float-outlet" data-float-outlet></div>';
    if (opts.bodyClass) {
      modal.querySelector(".d-modal__body").className += " " + opts.bodyClass;
    }
    var closeButton = modal.querySelector(".modal-close");
    if (closeButton) {
      modal.querySelector(".d-modal__title-text").textContent = opts.title || "";
      // @subtitle, under the title.
      if (opts.subtitle) {
        var subtitle = document.createElement("p");
        subtitle.className = "d-modal__subtitle-text";
        subtitle.textContent = opts.subtitle;
        modal.querySelector(".d-modal__title").appendChild(subtitle);
      }
      closeButton.title = t("modal.close");
    }
    var header = modal.querySelector(".d-modal__header");
    // <:headerBelowTitle>: after the title, before the close button.
    if (header && opts.headerBelowTitle) {
      var below = opts.headerBelowTitle();
      if (below) {
        header.insertBefore(below, closeButton);
      }
    }
    // <:headerPrimaryAction> in the mobile view: a cancel button before
    // the title, the action in the close button's place.
    var primary = null;
    if (header && opts.headerPrimaryAction && document.documentElement.classList.contains("mobile-view")) {
      header.classList.add("--has-primary-action");
      var dismiss = document.createElement("div");
      dismiss.className = "d-modal__dismiss-action";
      dismiss.innerHTML =
        '<button class="btn btn-text btn-transparent d-modal__dismiss-action-button" type="button"><span class="d-button-label"></span></button>';
      var dismissButton = dismiss.querySelector("button");
      dismissButton.title = t("modal.close");
      dismissButton.querySelector(".d-button-label").textContent = t("cancel");
      header.insertBefore(dismiss, header.firstChild);
      primary = document.createElement("div");
      primary.className = "d-modal__primary-action";
      closeButton.replaceWith(primary);
      closeButton = dismissButton;
    }
    var modalContainer = modal.querySelector(".d-modal__container");
    var body = modal.querySelector(".d-modal__body");

    var backdrop = document.createElement("div");
    backdrop.className = "d-modal__backdrop";

    var closing = false;
    var removed = false;

    function remove() {
      if (removed) {
        return;
      }
      removed = true;
      document.documentElement.removeEventListener("keydown", onKeydown, { capture: true });
      modal.remove();
      backdrop.remove();
      if (!document.querySelector(".d-modal")) {
        document.documentElement.classList.remove("modal-open");
      }
      if (active && active.modal === modal) {
        active = null;
      }
      if (opts.onClose) {
        opts.onClose();
      }
    }

    // #animatePopOff, then @closeModal.
    function close(initiatedBy) {
      if (closing || removed) {
        return;
      }
      // A @closeModal that may keep the modal open (PenalizeUser's
      // warnBeforeClosing).
      if (opts.beforeClose && opts.beforeClose(initiatedBy === "click-outside" ? initiatedBy : undefined) === false) {
        return;
      }
      closing = true;
      modal.classList.add("is-animating");
      modalContainer.classList.add("is-exiting");
      backdrop.classList.add("is-exiting");
      Promise.all([animationEnd(modalContainer), animationEnd(backdrop)]).then(remove);
    }

    // dTrapTab's tab stops: frames and tabindexed elements count, the
    // end guard does not.
    var focusEnd = modal.querySelector(".d-modal__focus-end");
    var wrappingBackwards = false;
    function tabStops() {
      return Array.prototype.filter.call(modal.querySelectorAll(FOCUSABLE + ", iframe"), function (el) {
        return el !== focusEnd && el.tabIndex >= 0 && el.offsetParent !== null;
      });
    }
    // Leaving a frame forward reaches the end guard (key events inside a
    // frame never reach the dialog): it sends focus round to the start.
    focusEnd.addEventListener("focus", function () {
      if (!wrappingBackwards) {
        (tabStops()[0] || body).focus({ preventScroll: true });
      }
    });

    function onKeydown(event) {
      // Keys go no further than the modal (handleDocumentKeydown).
      if (!modal.contains(document.activeElement)) {
        event.stopPropagation();
        event.preventDefault();
      }
      if (event.key === "Escape") {
        event.stopPropagation();
        // An open select-kit in the modal takes the Escape (its filter's
        // and header's keydown stop it before DModal's document listener
        // hears it): it closes and gives its header the focus.
        var kit = modal.querySelector("details.select-kit[open]");
        if (kit) {
          event.preventDefault();
          kit.open = false;
          var header = kit.querySelector("summary");
          if (header) {
            header.focus();
          }
          return;
        }
        close();
        return;
      }
      // dTrapTab: Tab cycles through the modal's focusable elements.
      if (event.key === "Tab") {
        var focusable = tabStops();
        if (!focusable.length) {
          event.preventDefault();
          return;
        }
        var first = focusable[0];
        var last = focusable[focusable.length - 1];
        if (event.shiftKey && (document.activeElement === first || !modal.contains(document.activeElement))) {
          if (last.tagName === "IFRAME" && document.activeElement === first) {
            // Let the browser enter the frame at its last tab stop, even
            // across origins: Shift+Tab from the end guard lands there.
            wrappingBackwards = true;
            focusEnd.focus({ preventScroll: true });
            wrappingBackwards = false;
            return;
          }
          last.focus();
          event.preventDefault();
        } else if (!event.shiftKey && (document.activeElement === last || !modal.contains(document.activeElement))) {
          first.focus();
          event.preventDefault();
        }
      }
    }

    if (closeButton) {
      closeButton.addEventListener("click", close);
    }
    backdrop.addEventListener("click", function (event) {
      if (event.button === 0) {
        close("click-outside");
      }
    });
    // Keeps the hamburger menu open under a backdrop click.
    backdrop.addEventListener("pointerdown", function (event) {
      event.stopPropagation();
    });

    if (primary) {
      opts.headerPrimaryAction(primary, close);
    }
    if (opts.body) {
      opts.body(body, close);
    }
    if (opts.footer) {
      var footer = document.createElement("div");
      footer.className = "d-modal__footer";
      modalContainer.insertBefore(footer, focusEnd);
      opts.footer(footer, close);
    }

    var target = container();
    target.appendChild(modal);
    target.appendChild(backdrop);
    document.documentElement.classList.add("modal-open");
    document.documentElement.addEventListener("keydown", onKeydown, { capture: true });

    // dTrapTab's autofocus: an [autofocus] element, else the body;
    // @autofocus="close" focuses the close button.
    var autofocus =
      opts.autofocus === "close" && closeButton ? closeButton : modal.querySelector("[autofocus]");
    (autofocus || body).focus({ preventScroll: true });

    // setupModal: the entering animation.
    modal.classList.add("is-animating");
    modalContainer.classList.add("is-entering");
    animationEnd(modalContainer).then(function () {
      modalContainer.classList.remove("is-entering");
      modal.classList.remove("is-animating");
    });

    active = { modal: modal, remove: remove };
    return close;
  }

  Discourse.modal = { show: show };
})();
