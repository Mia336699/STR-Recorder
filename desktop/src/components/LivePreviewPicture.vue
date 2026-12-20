<script setup lang="ts">
import { computed, ref, watch, onBeforeUnmount, nextTick } from "vue";
import { Maximize, Minimize, Pin, PinOff, Play, Volume2, VolumeX, X } from "@lucide/vue";
import { useI18n } from "vue-i18n";
import { useFastThumbnail } from "@/composables/useFastThumbnail";
import { livePreviews as previews } from "@/composables/useLivePreviews";
import { expandedWindowPin } from "@/composables/useExpandedWindowPin";
import { useNotify } from "@/composables/useNotify";
const props = defineProps<{ username: string; playable: boolean; thumbnail?: string | null }>();
const emit = defineEmits<{ "watch-in-app": [] }>();
const { t } = useI18n();
const { toast } = useNotify();
const { pinned, pending, setPinned } = expandedWindowPin;
const pinError = ref(false);
const entry = computed(() => previews.entries.get(props.username));
const image = useFastThumbnail(computed(() => props.thumbnail));
const failed = ref(false);
watch(image, () => { failed.value = false; });
const displayName = computed(() => props.username.replace(/^chaturbate~/, ""));
const volume = ref(100);
let lastNonzeroVolume = volume.value;
const hasSound = computed(() => previews.audible.value === props.username);
const muted = computed(() => !hasSound.value || volume.value === 0);
const video = ref<HTMLVideoElement | null>(null);
const playing = ref(false);
const buffering = ref(false);
const src = computed(() => entry.value?.state === "ready" ? entry.value.url : "");
const picture = ref<HTMLDialogElement | null>(null);
const fullscreenButton = ref<HTMLButtonElement | null>(null);
const expanded = ref(false);
const hasPicture = ref(false);
const canExpand = computed(() => props.playable && !!src.value && hasPicture.value);
const expandLabel = computed(() =>
  t(expanded.value ? "livePreview.exitFullscreen" : "livePreview.fullscreen"),
);

function restoreFocus() {
  const button = fullscreenButton.value;
  if (button?.getClientRects().length && !button.disabled) {
    button.focus({ preventScroll: true });
  } else {
    picture.value?.closest("main")?.focus({ preventScroll: true });
  }
}

function releaseWindowPin() {
  void setPinned(false, true).catch(() => {
    toast(t("livePreview.unpinFailed"), "error");
  });
}

async function toggleWindowPin() {
  if (!expanded.value || pending.value) return;

  pinError.value = false;
  try {
    await setPinned(!pinned.value);
  } catch {
    if (expanded.value) pinError.value = true;
  }
}

function closeExpanded() {
  if (!expanded.value) return;
  picture.value?.close();
  expanded.value = false;
  releaseWindowPin();
  void nextTick(restoreFocus);
}

function toggleExpanded() {
  if (expanded.value) {
    closeExpanded();
  } else if (canExpand.value && picture.value) {
    picture.value.showModal();
    expanded.value = true;
    pinError.value = false;
    if (pinned.value && !pending.value) releaseWindowPin();
    fullscreenButton.value?.focus({ preventScroll: true });
  }
}

watch(src, () => {
  closeExpanded();
  hasPicture.value = false;
  playing.value = false;
  buffering.value = false;
}, { flush: "sync" });
watch([video, muted, volume], ([element, isMuted, level]) => {
  if (!element) return;
  element.volume = level / 100;
  element.muted = isMuted;
}, { flush: "sync" });
watch(() => props.playable, playable => { if (!playable && entry.value) void previews.stop(props.username); });
function toggle() {
  if (entry.value && entry.value.state !== "error") void previews.stop(props.username);
  else if (props.playable) void previews.start(props.username);
}
function sound() {
  const wasMuted = muted.value;
  if (wasMuted && volume.value === 0) volume.value = lastNonzeroVolume;
  if (!wasMuted || !hasSound.value) previews.toggleSound(props.username);
  if (wasMuted) void video.value?.play().catch(() => {});
}

function adjustVolume(event: Event) {
  volume.value = (event.target as HTMLInputElement).valueAsNumber;
}

function rememberVolume() {
  if (volume.value > 0) lastNonzeroVolume = volume.value;
}

function playbackError(event: Event) {
  const element = event.target as HTMLVideoElement;
  const current = entry.value;
  if (current && current.state === "ready" && element === video.value && current.id === element.dataset.previewId) previews.fail(props.username, current.id);
}
onBeforeUnmount(() => {
  const main = expanded.value ? picture.value?.closest("main") : null;
  if (expanded.value) {
    picture.value?.close();
    releaseWindowPin();
  }
  if (main) void nextTick(() => main.focus({ preventScroll: true }));
  void previews.stop(props.username);
});
</script>
<template>
  <div class="aspect-video">
    <dialog ref="picture" class="live-preview-picture bg-muted overflow-hidden group"
      :class="{ 'cursor-pointer': !expanded && (playable || entry) }"
      :role="expanded ? 'dialog' : 'group'" :aria-label="displayName" @cancel.prevent="closeExpanded" @close="!picture?.open && closeExpanded()">
      <video v-if="src" :key="entry!.id" ref="video" :src="src" :data-preview-id="entry!.id"
        :muted="muted" autoplay playsinline preload="auto" class="w-full h-full object-contain bg-black"
        @loadedmetadata="hasPicture = !!video?.videoWidth"
        @playing="playing = true; buffering = false; hasPicture = !!video?.videoWidth" @waiting="buffering = true" @error="playbackError" />
      <img v-else-if="image && !failed" :key="image" :src="image" :alt="displayName" loading="lazy"
        class="w-full h-full object-cover" @error="failed = true" />
      <div v-else class="w-full h-full flex items-center justify-center text-4xl font-bold text-muted-foreground/20">{{ displayName[0]?.toUpperCase() }}</div>
      <div v-if="!entry && playable" class="absolute inset-0 flex items-center justify-center bg-black/10 opacity-80 group-hover:opacity-100 group-focus-within:opacity-100 pointer-events-none">
        <Play class="size-8 text-white fill-white/20" /><span class="absolute bottom-2 text-xs text-white">{{ t('livePreview.open') }}</span>
      </div>
      <div v-if="entry && (entry.state !== 'ready' || !playing || buffering)" class="absolute inset-0 flex items-center justify-center bg-black/55 text-white text-xs p-4 text-center pointer-events-none" role="status">
        {{ entry.state === 'error' ? (entry.message || t('livePreview.error')) : entry.state === 'retrying' ? (entry.message || t('livePreview.retrying')) : buffering || entry.state === 'ready' ? t('livePreview.buffering') : t('livePreview.connecting') }}
      </div>
      <button v-if="!expanded" type="button" class="absolute inset-0 z-10 focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-primary"
        :disabled="!playable && !entry" :aria-label="`${displayName} · ${entry && entry.state !== 'error' ? t('livePreview.close') : t('livePreview.open')}`"
        :aria-pressed="!!entry && entry.state !== 'error'" @click.stop="toggle" />
      <button v-if="entry?.state === 'error' && !expanded" type="button"
        class="absolute right-2 bottom-2 z-20 rounded bg-black/80 px-2 py-1 text-xs text-white focus-visible:ring-2 focus-visible:ring-white"
        @click.stop="emit('watch-in-app')">{{ t('streamerCard.watchInApp') }}</button>
      <template v-if="entry && entry.state !== 'error'">
        <span class="absolute top-2 left-2 bg-black/60 text-white text-[10px] rounded px-1.5 py-0.5 pointer-events-none">{{ t('livePreview.live') }}</span>
        <div class="absolute right-2 bottom-2 z-20 flex gap-1" @click.stop>
          <div class="flex items-center gap-1 rounded bg-black/65 pr-2 text-white">
            <button type="button" class="rounded p-2 focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-white"
              :title="muted ? t('livePreview.unmute') : t('livePreview.mute')"
              :aria-label="muted ? t('livePreview.unmute') : t('livePreview.mute')" :disabled="!src" @click="sound">
              <VolumeX v-if="muted" class="size-4" /><Volume2 v-else class="size-4" />
            </button>
            <input type="range" min="0" max="100" step="1" :value="volume"
              class="h-5 cursor-pointer accent-white focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-white disabled:opacity-50"
              :class="expanded ? 'w-24' : 'w-11'" :disabled="!src" :aria-label="`${displayName} · ${t('livePreview.volume')}`"
              :aria-valuetext="`${volume}%`" @input="adjustVolume" @change="rememberVolume" />
            <span aria-hidden="true" class="w-8 shrink-0 text-right text-[10px] tabular-nums">{{ volume }}%</span>
          </div>
          <button v-if="expanded" type="button"
            class="rounded bg-black/65 text-white p-2 aria-pressed:bg-white aria-pressed:text-black disabled:opacity-60"
            :aria-pressed="pinned" :disabled="pending"
            :aria-label="t(pinned ? 'livePreview.unpinWindow' : 'livePreview.pinWindow')"
            :title="t(pinned ? 'livePreview.unpinWindow' : 'livePreview.pinWindow')" @click.stop="toggleWindowPin">
            <PinOff v-if="pinned" class="size-4" /><Pin v-else class="size-4" />
          </button>
          <button ref="fullscreenButton" type="button" class="rounded bg-black/65 text-white p-2"
            :disabled="!canExpand" :aria-label="`${displayName} · ${expandLabel}`" :title="expandLabel"
            :aria-pressed="expanded" @click.stop="toggleExpanded">
            <Minimize v-if="expanded" class="size-4" /><Maximize v-else class="size-4" />
          </button>
          <button type="button" class="rounded bg-black/65 text-white p-2" :aria-label="t('livePreview.close')" :title="t('livePreview.close')" @click.stop="previews.stop(username)"><X class="size-4" /></button>
        </div>
      </template>
      <p v-if="expanded && pinError" role="status"
        class="absolute bottom-12 right-2 z-20 rounded bg-black/80 px-2 py-1 text-xs text-white">
        {{ t("livePreview.pinFailed") }}
      </p>
    </dialog>
  </div>
</template>

<style scoped>
/* The same video stays mounted when the dialog enters the window's top layer. */
.live-preview-picture {
  display: block;
  position: relative;
  width: 100%;
  height: 100%;
  max-width: none;
  max-height: none;
  margin: 0;
  padding: 0;
  border: 0;
  color: inherit;
}

.live-preview-picture[open] {
  position: fixed;
  inset: 0;
  width: 100%;
  height: 100%;
  background: black;
}

.live-preview-picture::backdrop {
  background: black;
}
</style>
