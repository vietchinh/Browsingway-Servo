// Browsingway: Element.animate() for overlays, injected into every document before page scripts.
//
// Servo has no usable Web Animations API yet (Element.animate is missing). Overlays use it for
// fades and bar animations, and wait for its "finish" event (mopimopi hides an element when its
// fade-out finishes). This covers that subset with a CSS transition from the first keyframe to
// the last: keyframes as an array or as { property: [values] }, a duration or { duration, delay,
// easing, fill }, and an Animation with finished, onfinish, "finish"/"cancel" events, finish()
// and cancel(). Steps that only exist between the first and last keyframe are skipped, and
// iterations/direction are ignored. Nothing is installed once Servo provides animate().
(() => {
  if (typeof Element.prototype.animate === "function") return;

  const ignored = new Set(["offset", "easing", "composite"]);
  const kebab = (name) => name.replace(/[A-Z]/g, (c) => "-" + c.toLowerCase());

  // [{a: 1}, {a: 2}] or {a: [1, 2]} -> [first frame, last frame]
  const endFrames = (keyframes) => {
    if (Array.isArray(keyframes)) return [keyframes[0] || {}, keyframes[keyframes.length - 1] || {}];
    const first = {}, last = {};
    for (const [name, values] of Object.entries(keyframes || {})) {
      const list = Array.isArray(values) ? values : [values];
      first[name] = list[0];
      last[name] = list[list.length - 1];
    }
    return [first, last];
  };

  class ShimAnimation extends EventTarget {
    constructor(element, keyframes, options) {
      super();
      const timing = typeof options === "number" ? { duration: options } : (options || {});
      this.id = timing.id || "";
      this.onfinish = null;
      this.oncancel = null;
      this.playState = "running";
      this.finished = new Promise((resolve, reject) => { this._resolve = resolve; this._reject = reject; });
      this.finished.catch(() => {}); // a cancelled animation rejects; nobody has to listen
      this._element = element;
      this._keepEnd = timing.fill === "forwards" || timing.fill === "both";

      const [first, last] = endFrames(keyframes);
      const names = [...new Set([...Object.keys(first), ...Object.keys(last)])].filter((n) => !ignored.has(n));
      const style = element.style;
      this._saved = { transition: style.transition };
      for (const name of names) this._saved[name] = style[name];

      const duration = Math.max(0, Number(timing.duration) || 0);
      const delay = Math.max(0, Number(timing.delay) || 0);
      const easing = timing.easing || "linear";
      style.transition = "none";
      for (const name of names) if (name in first) style[name] = first[name];
      element.getBoundingClientRect(); // start the transition from the first frame
      style.transition = names.map((n) => `${kebab(n)} ${duration}ms ${easing} ${delay}ms`).join(", ");
      for (const name of names) if (name in last) style[name] = last[name];
      this._names = names;
      this._last = last;
      this._timer = setTimeout(() => this.finish(), duration + delay);
    }

    _restore(keepEnd) {
      const style = this._element.style;
      style.transition = this._saved.transition;
      for (const name of this._names) {
        style[name] = keepEnd && name in this._last ? this._last[name] : this._saved[name];
      }
    }

    finish() {
      if (this.playState !== "running") return;
      clearTimeout(this._timer);
      this._restore(this._keepEnd);
      this.playState = "finished";
      this._resolve(this);
      const event = new Event("finish");
      if (typeof this.onfinish === "function") this.onfinish.call(this, event);
      this.dispatchEvent(event);
    }

    cancel() {
      if (this.playState !== "running") return;
      clearTimeout(this._timer);
      this._restore(false);
      this.playState = "idle";
      this._reject(new DOMException("The animation was cancelled", "AbortError"));
      const event = new Event("cancel");
      if (typeof this.oncancel === "function") this.oncancel.call(this, event);
      this.dispatchEvent(event);
    }

    play() {}
    pause() {}
  }

  Object.defineProperty(Element.prototype, "animate", {
    configurable: true,
    writable: true,
    value: function (keyframes, options) { return new ShimAnimation(this, keyframes, options); },
  });
})();
