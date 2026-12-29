"use strict";

const NON_TEXT_INPUT_TYPES = new Set([
  "button",
  "checkbox",
  "color",
  "date",
  "datetime-local",
  "file",
  "hidden",
  "image",
  "month",
  "number",
  "password",
  "radio",
  "range",
  "reset",
  "search",
  "submit",
  "time",
  "week"
]);

function deepActiveElement(root) {
  let el = root.activeElement;
  while (el && el.shadowRoot && el.shadowRoot.activeElement) {
    el = el.shadowRoot.activeElement;
  }
  return el;
}

function classifyEditableElement(el) {
  if (!el || el.nodeType !== Node.ELEMENT_NODE) {
    return { editable: false, kind: null };
  }

  if (el.isContentEditable) {
    return { editable: true, kind: "contenteditable" };
  }

  const tag = el.tagName ? el.tagName.toLowerCase() : "";
  if (tag === "textarea") {
    if (!el.disabled && !el.readOnly) {
      return { editable: true, kind: "textarea" };
    }
    return { editable: false, kind: null };
  }

  if (tag === "input") {
    if (!el.disabled && !el.readOnly) {
      const inputType = (el.getAttribute("type") || "text").toLowerCase();
      if (!NON_TEXT_INPUT_TYPES.has(inputType)) {
        return { editable: true, kind: `input:${inputType}` };
      }
    }
    return { editable: false, kind: null };
  }

  if (
    el.getAttribute("role") === "textbox" &&
    el.getAttribute("aria-readonly") !== "true" &&
    el.closest &&
    el.closest("[contenteditable]")
  ) {
    return { editable: true, kind: "contenteditable" };
  }

  return { editable: false, kind: null };
}

chrome.runtime.onMessage.addListener((message, _sender, sendResponse) => {
  if (!message || message.op !== "get_focus_state") {
    return false;
  }

  const documentFocused = document.hasFocus();
  const active = deepActiveElement(document);
  const { editable, kind } = classifyEditableElement(active);

  sendResponse({
    document_focused: documentFocused,
    editable_focused: documentFocused && editable,
    field_kind: kind
  });
  return false;
});
