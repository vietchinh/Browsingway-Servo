Browsingway
===========

Dalamud plugin for rendering browser overlays in-game.

Enables you to play in fullscreen (and G-SYNC) while having access to e.g. ACT overlays.

This fork renders overlays with the [Servo](https://servo.org) web engine
([GitHub](https://github.com/servo/servo)) instead of Chromium (CEF).

> **Servo is experimental.** It is a young engine (pre-1.0) and does not support everything
> Chromium does: some pages may render differently or not work, video does not play, and
> WebGL is limited to WebGL 1. ACT-style overlays are the main target. If an overlay you rely
> on breaks, the official Browsingway (Chromium) remains the dependable choice.

It is not in the official Dalamud repository; to install it, add this custom plugin repository in Dalamud
(Settings > Experimental > Custom Plugin Repositories) and install "Browsingway (Servo)":

    https://github.com/vietchinh/Browsingway-Servo/releases/latest/download/pluginmaster.json

Disable the official Browsingway while using it. Your overlays are imported from it on first start.

This fork of [Browsingway](https://github.com/Styr1x/Browsingway) by Styr1x keeps all of its features
(listed below) and changes:

* Servo web engine
    * Overlays are rendered with Servo instead of Chromium (CEF); there is no CEF download.
    * Frames go to the game as shared GPU textures, without copies.
* One renderer process per overlay
    * Each overlay has its own cookies, localStorage and cache, and a crashing overlay restarts on its own without affecting the others.
* Page features filled in for Servo
    * WebGL 1, `<audio>` playback (WAV, MP3, Ogg Vorbis, FLAC), `<select>` dropdowns and alert/confirm/prompt dialogs drawn in-game.
    * Dev tools through Firefox's about:debugging.
* Easy switch from Browsingway
    * Your overlays are imported from the official plugin on first start.
    * `/bws` works like `/bw`, also while the official plugin is installed.

This project is a fork off ackwell's BrowserHost plugin (https://github.com/ackwell/BrowserHost). The original scope of the project was to add Endwalker support and nothing more. However since then a few new features and improvements have been added:

* DPI awareness
    * The displayed browser overlays are scaled correctly in regards to your display's dpi. This essentially means you get the same sized output as you get from your browser.
* Zoom support
    * Overlays can be zoomed in and out to make them smaller and bigger, same way your browser's zoom works.
* Opacity support
    * Make your overlays as transparent as you like.
* Framerate configurable
    * The rendering framerate for each individual overlay can now be set.
* Disable support
    * Completly disable an overlay without deleting it.
* Mute support
   * Can mute specific overlays.
* ACT optimizations
   * Optimizes the overlay handling for ACT overlays. Also enables and disables them depending on if ACT itself is running.
* Servo web engine
    * Overlays are rendered with Servo instead of Chromium (CEF); there is no CEF download any more.
* Project cleanup
    * Everything now uses .net 7
    * Nullable enabled
    * DalamudPackager for easier deployment
    * Some source cleanups
* Minor stability improvements


### Future (Roadmap)
The initial release focused on making the overlays work again, the focus now rests on rewriting core parts to make the plugin more robust and easier to maintain.

You can also open an issue for new feature requests.

## ACT support ##
For ACT overlays to work correctly the overlay WSServer has to be enabled. ACT also provides an URL generator that will create the correct URLs to use within Browsingway:

![image](https://user-images.githubusercontent.com/569324/148692825-f29e41ae-cec5-4144-974f-394e14ec108a.png)

You might also want to enable 'ACT optimizations' inside Browsingway for the specifc overlays, this will also enable and disable them automatically if ACT is running or not running.

## Linux Support ##

Browsingway works in Linux, but is experimental and *not supported*.

- Newer versions of Dalamud / XIVLauncher.Core include the necessary .NET dependencies, so you should not install your own into the Wine/Proton prefix - they can conflict and cause crashing issues.
- If you encounter performance issues, try using a more recent version of Proton to run FFXIV. Proton-GE 10.27 works well, but others may also. 
- You may need to use a custom fork of XIVLauncher in order to change Wine/Proton versions.

### Troubleshooting
- If your Wine version has changed, you may need to clear your Wine or Proton prefix. This can be done from the `Wine` tab in XIVLauncher's settings.
