<script setup lang="ts">
import { computed } from "vue";
import { openUrl } from "@tauri-apps/plugin-opener";
import type { StreamerEntry } from "@/stores/streamers";
import { Switch } from "@/components/ui/switch";
import { Label } from "@/components/ui/label";
import { useI18n } from "vue-i18n";
import { publicRoomUrl, roomDisplayName, roomPlatform } from "@/lib/rooms";
import { call } from "@/lib/api";
import { useNotify } from "@/composables/useNotify";
import { livePreviews } from "@/composables/useLivePreviews";
import LivePreviewPicture from "./LivePreviewPicture.vue";
import ActionMenu from "./ActionMenu.vue";
const props = defineProps<{streamer:StreamerEntry; stopping?: boolean}>();
const emit = defineEmits<{remove:[]; start:[]; stop:[]; 'toggle-auto':[enabled:boolean]}>();
const { t, locale } = useI18n();
const { toast } = useNotify();
const browserUrl = computed(() => props.streamer.is_online ? publicRoomUrl(props.streamer.username) : null);
const actions = computed(() => [
  { key: 'watch-in-app', label: t('streamerCard.watchInApp') },
  ...(browserUrl.value ? [{ key: 'open-room', label: t('streamerCard.openInBrowser') }] : []),
  { key: 'remove', label: t('streamerCard.removeTitle'), danger: true },
]);

async function selectAction(key: string) {
  if (key === 'remove') {
    emit('remove');
  } else if (key === 'watch-in-app') {
    await watchInApp();
  } else if (key === 'open-room' && browserUrl.value) {
    try {
      await openUrl(browserUrl.value);
    } catch {
      toast(t('streamerCard.openInBrowserFailed'), 'error');
    }
  }
}
async function watchInApp() {
  try {
    await call("open_room_webview", {
      username: props.streamer.username,
      chinese: locale.value.toLowerCase().startsWith("zh"),
    });
  } catch {
    toast(t("streamerCard.watchInAppFailed"), "error");
  }
}
const displayName = computed(() => roomDisplayName(props.streamer.username));
const writing = computed(() => props.streamer.is_recording);
const platform = computed(() => roomPlatform(props.streamer.username));
const lastEnd = computed(() => {
  const iso = props.streamer.last_stream_ended_at;
  if (!iso) return null;
  const date = new Date(iso);
  if (!Number.isFinite(date.getTime())) return null;
  const sameYear = date.getFullYear() === new Date().getFullYear();
  const short = new Intl.DateTimeFormat(locale.value, {
    month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit",
    ...(sameYear ? {} : { year: "numeric" }),
  }).format(date);
  const full = new Intl.DateTimeFormat(locale.value, { dateStyle: "long", timeStyle: "medium" }).format(date);
  return { iso, short, full };
});
const watching = computed(() => { const e = livePreviews.entries.get(props.streamer.username); return !!e && e.state !== 'error'; });
</script>
<template>
  <article class="streamer-card" :class="{recording:writing,watching,offline:!streamer.is_online && !!streamer.status}" :aria-label="displayName">
    <div class="streamer-media">
      <LivePreviewPicture :username="streamer.username" :playable="streamer.is_online && streamer.is_recordable" :thumbnail="streamer.thumbnail_url" @watch-in-app="watchInApp" />
      <span v-if="!watching" class="picture-state" :class="{public:streamer.is_recordable,restricted:streamer.is_online && !streamer.is_recordable}">{{ streamer.is_online ? streamer.status : streamer.status ? t('streamerCard.offline') : t('common.loading') }}</span>
      <span v-if="!streamer.is_online && streamer.status" class="stale-note">{{ t('ui.stale') }}</span>
    </div>
    <div class="streamer-body"><div class="streamer-identity">
      <div class="streamer-name"><strong :title="displayName">{{ displayName }}</strong><ActionMenu :label="`${displayName} · ${t('ui.more')}`" :items="actions" @select="selectAction" /></div>
      <div class="streamer-meta"><span class="platform-mark" :class="{cb:platform === 'Chaturbate'}">{{ platform[0] }}</span><span class="streamer-platform">{{ platform }}</span><time v-if="lastEnd" class="streamer-last-end" :datetime="lastEnd.iso" :title="t('streamerCard.lastEndObserved', { time: lastEnd.full })">{{ t('streamerCard.lastEnd', { time: lastEnd.short }) }}</time><span v-else class="streamer-last-end" :title="t('streamerCard.lastEndUnknown')">{{ t('streamerCard.lastEndUnknown') }}</span><span class="streamer-state" :class="{rec:writing}">{{ writing ? `● ${t('streamerCard.recording')}` : streamer.is_online ? t('ui.online') : streamer.status ? t('streamerCard.offline') : t('common.loading') }}</span></div>
    </div><div class="streamer-actions">
      <button type="button" :class="{stop:streamer.is_recording}" :disabled="stopping || (!streamer.is_recording && !streamer.is_recordable)" :title="!streamer.is_recordable ? streamer.status : ''" @click="streamer.is_recording ? emit('stop') : emit('start')">{{ stopping ? t('clips.stopping') : streamer.is_recording ? `■ ${t('streamerCard.stopRecording')}` : `● ${t('streamerCard.startRecording')}` }}</button>
      <div class="streamer-auto"><Switch :id="`auto-${streamer.username}`" :aria-label="`${displayName} · ${t('ui.auto')}`" :model-value="streamer.auto_record" @update:model-value="emit('toggle-auto',$event)" /><Label :for="`auto-${streamer.username}`">{{ t('ui.auto') }}</Label></div>
    </div></div>
  </article>
</template>
