// Run only in Deno. The share is read from the anonymous input pipe. No argv,
// subprocesses, file reads, cookies, remote imports, logging or audio uploads.
import Client from "@vot.js/core";
import { VideoTranslationStatus as Status } from "@vot.js/core/types/providers/yandex";
import { convertSubs } from "@vot.js/shared/utils/subs";
import config from "@vot.js/shared/config";
import { LoggerLevel } from "@vot.js/shared/types/logger";
config.loggerLevel = LoggerLevel.SILENCE;

async function result(url, requestLang, responseLang, mode) {
  const videoId = new URL(url).pathname;
  const videoData = { videoId, host: "yandexdisk", url: "https://yadi.sk" + videoId };
  const client = new Client();
  if (mode === "subs") {
    const data = await client.getSubtitles({videoData, requestLang});
    return data.subtitles.find(t => t.translatedLanguage === responseLang)?.translatedUrl;
  }
  for (;;) {
    const r = await client.translateVideo({
      videoData, requestLang, responseLang, shouldSendFailedAudio: false,
      extraOpts: {useLivelyVoice: false}
    });
    if (r.status === Status.FINISHED && r.translated) return r.url;
    if (r.status === Status.AUDIO_REQUESTED) throw Error();
    await new Promise(resolve => setTimeout(resolve, 30000));
  }
}

async function main() {
  const [from, to, mode] = Deno.args;
  const link = await new Response(Deno.stdin.readable).text();
  if (!/^https:\/\/(?:disk\.yandex\.(?:ru|com)|yadi\.sk)\/[di]\/[a-zA-Z0-9_-]{6,128}$/.test(link)) throw Error();
  const url = new URL(await result(link, from, to, mode));
  if (url.protocol !== "https:" || url.username || url.password) throw Error();
  if (mode === "preview") return;
  const response = await fetch(url, {redirect:"error", headers:{"User-Agent":config.userAgent}});
  if (!response.ok || !response.body) throw Error();
  const subs = mode === "subs";
  let left = (subs ? 8 : 384) * 1024 * 1024;
  const stream = response.body.pipeThrough(new TransformStream({
    transform(chunk, controller) {
      left -= chunk.length;
      if (left < 0) throw Error();
      controller.enqueue(chunk);
    }
  }));
  if (subs) {
    const srt = convertSubs(await new Response(stream).json(), "srt");
    if (new TextEncoder().encode(srt).length > 2 * 1024 * 1024) throw Error();
    await Deno.writeTextFile("track.srt", srt, {createNew:true});
  } else {
    await Deno.writeFile("track.mp3", stream, {createNew:true});
  }
}
try { await main(); } catch { Deno.exit(1); }
