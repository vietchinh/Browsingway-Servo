// Browsingway audio bridge, injected into every document before page scripts run.
//
// Servo is built without GStreamer, so <audio> elements cannot play. This shim takes over
// play()/pause()/volume/muted/loop of HTMLAudioElement, fetches the sound with the page's
// own fetch() (so cookies/CORS behave as usual) and hands the bytes to the renderer
// process through a marked console message; the renderer decodes and plays them with
// rodio. When playback ends the renderer calls window.__browsingwayAudio.ended(id, token);
// when it drops a loaded file to save memory it calls evicted(src).
//
// Element ids carry a random per-document prefix, so the renderer never confuses elements of
// different documents (each frame and each reload runs its own copy of this script). Every
// play() gets a new token, so an "ended" that crosses a newer play() is ignored.
(() => {
  if (window.__browsingwayAudio) return;
  const MARK = "\u0001browsingway-audio:";
  const debug = console.debug.bind(console);
  const send = (msg) => debug("%s", MARK + JSON.stringify(msg));
  const loaded = new Map(); // src -> Promise<void>
  const elements = new Map(); // id -> element, while it plays (the renderer reports its end)
  const documentKey = Math.random().toString(36).slice(2, 10);
  let nextId = 1;
  let nextToken = 1;

  const toBase64 = (buffer) => {
    const bytes = new Uint8Array(buffer);
    let binary = "";
    for (let i = 0; i < bytes.length; i += 0x8000) {
      binary += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
    }
    return btoa(binary);
  };

  const load = (src) => {
    if (!loaded.has(src)) {
      loaded.set(src, fetch(src)
        .then((response) => {
          if (!response.ok) throw new Error("HTTP " + response.status);
          return response.arrayBuffer();
        })
        .then((buffer) => send({ op: "load", src, data: toBase64(buffer) }))
        .catch((error) => { loaded.delete(src); throw error; }));
    }
    return loaded.get(src);
  };

  const state = (el) => {
    if (!el.__bw) {
      el.__bw = { id: documentKey + "-" + nextId++, token: 0, paused: true, restart: false, volume: 1, muted: false, loop: false };
    }
    return el.__bw;
  };
  const fire = (el, type) => el.dispatchEvent(new Event(type));
  const sourceOf = (el) => {
    if (el.src) return el.src;
    const source = el.querySelector("source[src]");
    return source ? source.src : "";
  };
  const effectiveVolume = (s) => (s.muted ? 0 : s.volume);

  const proto = HTMLAudioElement.prototype;
  const define = (name, descriptor) =>
    Object.defineProperty(proto, name, Object.assign({ configurable: true }, descriptor));

  define("play", {
    value: function () {
      const s = state(this);
      const src = sourceOf(this);
      if (!src) return Promise.reject(new DOMException("No source", "NotSupportedError"));
      const absolute = new URL(src, document.baseURI).href;
      s.paused = false;
      fire(this, "play");
      return load(absolute).then(
        () => {
          if (s.paused) return;
          s.token = nextToken++;
          elements.set(s.id, this);
          send({ op: "play", id: s.id, token: s.token, src: absolute, volume: effectiveVolume(s), loop: s.loop, restart: s.restart });
          s.restart = false;
          fire(this, "playing");
        },
        (error) => {
          s.paused = true;
          fire(this, "error");
          throw new DOMException(String(error), "NotSupportedError");
        });
    },
  });
  define("pause", {
    value: function () {
      const s = state(this);
      if (s.paused) return;
      s.paused = true;
      send({ op: "pause", id: s.id });
      fire(this, "pause");
    },
  });
  define("paused", { get() { return state(this).paused; } });
  define("volume", {
    get() { return state(this).volume; },
    set(value) {
      const s = state(this);
      s.volume = Math.min(1, Math.max(0, Number(value)));
      send({ op: "volume", id: s.id, volume: effectiveVolume(s) });
      fire(this, "volumechange");
    },
  });
  define("muted", {
    get() { return state(this).muted; },
    set(value) {
      const s = state(this);
      s.muted = !!value;
      send({ op: "volume", id: s.id, volume: effectiveVolume(s) });
      fire(this, "volumechange");
    },
  });
  // Only rewinding is supported (the usual pause(); currentTime = 0; play() restart): the next
  // play() starts over instead of resuming. Reading keeps the native value.
  const nativeCurrentTime = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, "currentTime");
  define("currentTime", {
    get() { return nativeCurrentTime ? nativeCurrentTime.get.call(this) : 0; },
    set(value) {
      if (Number(value) !== 0) return;
      const s = state(this);
      s.restart = true;
      if (!s.paused) this.play();
    },
  });
  define("loop", {
    get() { return state(this).loop; },
    set(value) { state(this).loop = !!value; },
  });

  Object.defineProperty(window, "__browsingwayAudio", {
    value: Object.freeze({
      ended(id, token) {
        const el = elements.get(id);
        if (!el || el.__bw.token !== token) return;
        elements.delete(id);
        el.__bw.paused = true;
        fire(el, "ended");
      },
      evicted(src) {
        loaded.delete(src);
      },
    }),
  });
})();
