// Sub-only Twitch VODs for the broadcasts Brick lists (its streamers and the
// tracked RWF guilds). Ported from TwitchNoSub (https://github.com/besuper/TwitchNoSub,
// Apache-2.0, commit 4b30ed4): src/app.js replaces window.Worker so Twitch's
// player worker runs src/patch_amazonworker.js first. TwitchNoSub loads that file
// with importScripts; Brick prepends it to the worker source, as TwitchNoSub's
// own tools/patch.js does. TwitchNoSub runs in every twitch.tv frame (manifest.json
// all_frames, since 0.9.2); Brick runs only in the Twitch embed of its own player
// page, and only for the VOD that page opened.
(() => {
  const wrapperOrigin = __BRICK_WRAPPER_ORIGIN__;
  if (window === window.top || window.parent !== window.top || location.origin !== 'https://player.twitch.tv') return;
  const ancestors = location.ancestorOrigins;
  if (ancestors && (ancestors.length !== 1 || ancestors[0] !== wrapperOrigin)) return;
  const vod = /^v?([0-9]{1,30})$/.exec(new URLSearchParams(location.search).get('video') || '')?.[1];
  if (!vod) return;
  // Same VOD ID extraction as the usher branch of patch_amazonworker.js.
  const patch = `const brickVod = ${JSON.stringify(vod)};
function brickAllowsVod(url) { return url.split(".m3u8")[0].split("/").at(-1) === brickVod; }
` + __BRICK_TWITCH_VOD_WORKER__;

  // From TwitchNoSub src/app.js, itself from vaft
  // (https://github.com/pixeltris/TwitchAdSolutions/blob/master/vaft/vaft.user.js#L299)
  function getWasmWorkerJs(twitchBlobUrl) {
    var req = new XMLHttpRequest();
    req.open('GET', twitchBlobUrl, false);
    req.overrideMimeType("text/javascript");
    req.send();
    return req.responseText;
  }

  const oldWorker = window.Worker;

  window.Worker = class Worker extends oldWorker {
    constructor(twitchBlobUrl) {
      var workerString = getWasmWorkerJs(`${twitchBlobUrl.replaceAll("'", "%27")}`);

      const blobUrl = URL.createObjectURL(new Blob([`${patch}
${workerString}`]));

      super(blobUrl);
    }
  };
})();
