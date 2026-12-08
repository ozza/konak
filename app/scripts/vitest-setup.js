// i18n.ts reads the WebView's language and sets <html lang> when it loads; give it what it reads.
globalThis.document ??= /** @type {any} */ ({ documentElement: {} });
