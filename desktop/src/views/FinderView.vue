<!--
    主播查找页面 / Streamer Finder View

    支持两种查找方式：
    1. 人脸查找：上传图片，通过 camgirlfinder.net 的人脸识别 API 查找相似主播
    2. 名字查找：输入主播名，通过 camgirlfinder.net 的名字搜索 API 查找主播
-->
<script setup lang="ts">
import { computed, ref, onMounted, onBeforeUnmount } from "vue";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { ImageIcon, Loader2, Search, X } from "@lucide/vue";
import { useScrollbar } from "@/composables/useScrollbar";
import {
	Dialog,
	DialogContent,
	DialogDescription,
	DialogTitle,
} from "@/components/ui/dialog";
import { useNotify } from "@/composables/useNotify";
import { useStreamersStore } from "@/stores/streamers";
import { call } from "@/lib/api";
import { finderRoomIdentity, roomDisplayName } from "@/lib/rooms";
import { useI18n } from "vue-i18n";

const { toast, confirm } = useNotify();
const streamersStore = useStreamersStore();
const { t } = useI18n();

onMounted(() => {
	void streamersStore.initListeners();
	void streamersStore.fetchStreamers();
});

// 正在添加中的主播集合，防止重复点击
const addingSet = ref(new Set<string>());

// 验证状态缓存：平台与用户名组成的房间标识 -> "checking" | "exists" | "not_found" | "timeout"
const verifyCache = ref(
	new Map<string, "checking" | "exists" | "not_found" | "timeout">(),
);

async function verifyStreamer(username: string) {
	if (verifyCache.value.has(username)) return;
	const next = new Map(verifyCache.value);
	next.set(username, "checking");
	verifyCache.value = next;

	try {
		const res = await call<{ exists: boolean }>("verify_streamer", {
			username,
		});
		const m = new Map(verifyCache.value);
		m.set(username, res.exists ? "exists" : "not_found");
		verifyCache.value = m;
	} catch {
		// Verification errors remain explicit; they are not proof that the room exists.
		const m = new Map(verifyCache.value);
		m.set(username, "timeout");
		verifyCache.value = m;
	}
}

function retryVerify(username: string) {
	verifyCache.value.delete(username);
	void verifyStreamer(username);
}

type FinderRoom<T> = T & { identity: string | null };

function withRoomIdentity<T extends { platform: string }>(result: T, name: string): FinderRoom<T> {
	return { ...result, identity: finderRoomIdentity(result.platform, name) };
}

function verifyAll(results: { identity: string | null }[]) {
	for (const { identity } of results) {
		if (identity && !isAdded(identity)) void verifyStreamer(identity);
	}
}

async function addToList(username: string) {
	if (
		addingSet.value.has(username) ||
		isAdded(username) ||
		verifyCache.value.get(username) !== "exists"
	)
		return;
	addingSet.value = new Set(addingSet.value).add(username);
	try {
		await streamersStore.addStreamer(username, true);
		toast(t("finder.card.addedToast", { username: roomDisplayName(username) }), "success");
	} catch (e) {
		toast(e instanceof Error ? e.message : String(e), "error");
	} finally {
		const next = new Set(addingSet.value);
		next.delete(username);
		addingSet.value = next;
	}
}

function isAdded(username: string) {
	return streamersStore.streamers.some(
		(s) => s.username.toLowerCase() === username.toLowerCase(),
	);
}

// ─── Types ───────────────────────────────────────────────────────────────────

interface PredictionUrls {
	profile: string;
	externalProfile: string;
	faceImage: string;
	fullImage: string;
}

/** 人脸搜索结果条目 */
interface Prediction {
	platform: string;
	model: string;
	gender: string;
	distance: number;
	probability: "high" | "medium" | "low";
	seen: string;
	accountSeen: string;
	urls: PredictionUrls;
}

interface JobUrls {
	job: string;
	fullImage: string;
	faceImage?: string;
}

interface Job {
	id: string;
	status: "active" | "finished" | "failed" | "noface";
	error?: string | null;
	created: string;
	duration: number;
	urls: JobUrls;
	predictions?: Prediction[];
}

interface PersonUrls {
	faceImage: string;
	fullImage: string;
}

interface Person {
	person: number;
	faces: number;
	seen: string;
	firstSeen: string;
	lastSeen: string;
	urls: PersonUrls;
}

interface ModelUrls {
	profile: string;
	externalProfile: string;
}

/** 名字搜索结果条目 */
interface ModelResult {
	name: string;
	platform: string;
	gender: string;
	distance: number;
	faces: number;
	firstSeen: string;
	lastSeen: string;
	persons: Person[];
	urls: ModelUrls;
}

// ─── Platform / gender maps ───────────────────────────────────────────────────

const PLATFORM_LABELS: Record<string, string> = {
	atv: "AmateurTV",
	bc: "BongaCams",
	c4: "Cam4",
	cb: "Chaturbate",
	cs: "CamSoda",
	ctv: "CherryTV",
	f4f: "Flirt4Free",
	im: "ImLive",
	lj: "LiveJasmin",
	mfc: "MyFreeCams",
	sc: "StripChat",
	sm: "Streamate",
	sr: "StreamRay",
	stv: "ShowUpTV",
	xl: "XloveCam",
};

const PROBABILITY_COLORS: Record<string, string> = {
	high: "text-[var(--live)]",
	medium: "text-[var(--warning)]",
	low: "text-muted-foreground",
};

// ─── State ───────────────────────────────────────────────────────────────────

const activeTab = ref<"face" | "name">("name");
const requests = new AbortController();
onBeforeUnmount(() => {
	requests.abort();
	faceRequest?.abort();
	releaseFacePreview();
});
const bgMode = ref(false);

// Face search
const dragOver = ref(false);
type AvatarSource = { type: "avatar"; url: string; name: string; platform: string };
type FaceSource = AvatarSource | { type: "file"; url: string; file: File };

const faceSource = ref<FaceSource | null>(null);
const previewUrl = computed(() => faceSource.value?.url ?? null);
let faceRequest: AbortController | undefined;
const faceResults = ref<FinderRoom<Prediction>[]>([]);
const faceJobUrls = ref<JobUrls | null>(null);
const faceLoading = ref(false);
const faceError = ref<string | null>(null);
const faceSearched = ref(false);

// Name search
const nameQuery = ref("");
const nameResults = ref<FinderRoom<ModelResult>[]>([]);
const nameLoading = ref(false);
const nameError = ref<string | null>(null);
const nameSearched = ref(false);

// ─── Helpers ─────────────────────────────────────────────────────────────────

const CGF_API = "https://api.camgirlfinder.net";

async function cgfFetch(url: string, init?: RequestInit) {
	const headers = new Headers(init?.headers);
	headers.set("User-Agent", "StripchatRecorder/1.0");
	const res = await fetch(url, { ...init, headers, signal: init?.signal ?? requests.signal });
	if (!res.ok) {
		const text = await res.text().catch(() => res.statusText);
		let msg = text;
		try {
			const j = JSON.parse(text);
			msg = j?.error ?? text;
		} catch {}
		throw new Error(msg || `HTTP ${res.status}`);
	}
	return res;
}

function platformLabel(code: string) {
	return PLATFORM_LABELS[code] ?? code.toUpperCase();
}

function genderLabel(code: string) {
	return t(`finder.gender.${code}`) || code;
}

function probabilityLabel(code: string) {
	const labels: Record<string, string> = {
		high: t("finder.card.probHigh"),
		medium: t("finder.card.probMedium"),
		low: t("finder.card.probLow"),
	};
	return labels[code] ?? code;
}

function formatDate(iso: string) {
	return new Date(iso).toLocaleDateString("zh-CN", {
		year: "numeric",
		month: "2-digit",
		day: "2-digit",
	});
}

// ─── Face search ─────────────────────────────────────────────────────────────

function releaseFacePreview() {
	if (faceSource.value?.type === "file") URL.revokeObjectURL(faceSource.value.url);
}

function resetFaceResults() {
	faceResults.value = [];
	faceError.value = null;
	faceSearched.value = false;
	faceJobUrls.value = null;
}

function replaceFaceSource(source: FaceSource | null) {
	faceRequest?.abort();
	faceRequest = undefined;
	faceLoading.value = false;
	releaseFacePreview();
	faceSource.value = source;
	resetFaceResults();
}

function searchFromAvatar(model: ModelResult) {
	const url = model.persons[0]?.urls.faceImage;
	if (!url) return;
	const { name, platform } = model;
	const current = faceSource.value;
	activeTab.value = "face";
	if (current?.type === "avatar" && current.url === url && current.name === name
		&& current.platform === platform && faceLoading.value) return;
	replaceFaceSource({ type: "avatar", url, name, platform });
	void doFaceSearch();
}

function searchByFaceUrl(url: string, signal = requests.signal) {
	return cgfFetch(`${CGF_API}/search?url=${encodeURIComponent(url)}`, { signal });
}

function setFile(file: File) {
	if (faceLoading.value) return;
	if (!file.type.startsWith("image/")) {
		faceError.value = t("finder.face.invalidFile");
		return;
	}
	if (file.size > 10 * 1024 * 1024) {
		faceError.value = t("ui.imageTooLarge");
		return;
	}
	replaceFaceSource({ type: "file", url: URL.createObjectURL(file), file });
}

function onFileInput(e: Event) {
	const f = (e.target as HTMLInputElement).files?.[0];
	if (f) setFile(f);
}

function onDrop(e: DragEvent) {
	dragOver.value = false;
	const f = e.dataTransfer?.files?.[0];
	if (f) setFile(f);
}

function onPaste(e: ClipboardEvent) {
	const f = Array.from(e.clipboardData?.files ?? []).find((f) =>
		f.type.startsWith("image/"),
	);
	if (f) setFile(f);
}

async function pollJob(jobId: string, signal = requests.signal): Promise<Job> {
	for (let i = 0; i < 60; i++) {
		await new Promise<void>((resolve, reject) => {
			if (signal.aborted) {
				reject(new DOMException("Aborted", "AbortError"));
				return;
			}
			const abort = () => {
				clearTimeout(timer);
				reject(new DOMException("Aborted", "AbortError"));
			};
			const timer = setTimeout(() => {
				signal.removeEventListener("abort", abort);
				resolve();
			}, 2000);
			signal.addEventListener("abort", abort, { once: true });
		});
		const res = await cgfFetch(`${CGF_API}/jobs/${jobId}`, { signal });
		const job: Job = await res.json();
		if (
			job.status === "finished" ||
			job.status === "failed" ||
			job.status === "noface"
		) {
			return job;
		}
	}
	throw new Error(t("finder.face.timeout"));
}

async function doFaceSearch() {
	const source = faceSource.value;
	if (!source || faceLoading.value) return;

	const request = new AbortController();
	faceRequest = request;
	const { signal } = request;
	faceLoading.value = true;
	let started = false;

	try {
		let upload: FormData | undefined;
		if (source.type === "file") {
			const agreed = await confirm({
				title: t("ui.faceConfirm"),
				message: `${source.file.name}\n\n${t("ui.faceConfirmHint")}`,
				confirmText: t("ui.faceSend"),
			});
			if (!agreed || signal.aborted) return;
			upload = new FormData();
			upload.append("image", source.file);
		}

		started = true;
		resetFaceResults();
		const res = upload
			? await cgfFetch(`${CGF_API}/search`, { method: "POST", body: upload, signal })
			: await searchByFaceUrl(source.url, signal);
		let job: Job = await res.json();
		if (signal.aborted) return;
		faceJobUrls.value = job.urls;

		if (job.status === "active") {
			job = await pollJob(job.id, signal);
			if (signal.aborted) return;
			faceJobUrls.value = job.urls;
		}

		if (job.status === "noface") {
			faceError.value = t("finder.face.noFace");
		} else if (job.status === "failed") {
			faceError.value = job.error ?? t("finder.face.searchFailed");
		} else {
			const predictions = job.predictions ?? [];
			const matches = source.type === "avatar"
				? predictions.filter((p) => p.platform.toLowerCase() !== source.platform.toLowerCase()
					|| p.model.trim().toLowerCase() !== source.name.trim().toLowerCase())
				: predictions;
			faceResults.value = matches.map((p) => withRoomIdentity(p, p.model));
			verifyAll(faceResults.value);
		}
	} catch (e) {
		if (!signal.aborted) faceError.value = e instanceof Error ? e.message : String(e);
	} finally {
		if (faceRequest === request && !signal.aborted) {
			faceRequest = undefined;
			faceLoading.value = false;
			if (started) faceSearched.value = true;
		}
	}
}

function clearFace() {
	replaceFaceSource(null);
}

// ─── Name search ─────────────────────────────────────────────────────────────

async function doNameSearch() {
	const q = nameQuery.value.trim();
	if (q.length < 3 || nameLoading.value) return;
	nameLoading.value = true;
	nameError.value = null;
	nameResults.value = [];
	nameSearched.value = false;

	try {
		const res = await cgfFetch(
			`${CGF_API}/models/search?model=${encodeURIComponent(q)}`,
		);
		const results = (await res.json()) as ModelResult[];
		nameResults.value = results.map((m) => withRoomIdentity(m, m.name));
		verifyAll(nameResults.value);
	} catch (e) {
		nameError.value = e instanceof Error ? e.message : String(e);
	} finally {
		nameLoading.value = false;
		nameSearched.value = true;
	}
}

function onNameKeydown(e: KeyboardEvent) {
	if (e.key === "Enter") doNameSearch();
}

// ─── Similar-face dialog (triggered from name results) ────────────────────────

const dialogOpen = ref(false);
const dialogModel = ref<ModelResult | null>(null);
const dialogResults = ref<FinderRoom<Prediction>[]>([]);
const dialogLoading = ref(false);
const dialogError = ref<string | null>(null);
const dialogFaceImage = ref<string | null>(null);

const dialogScrollEl = ref<HTMLElement | null>(null);
useScrollbar(dialogScrollEl);

async function openSimilarDialog(m: ModelResult) {
	const faceUrl = m.persons[0]?.urls.faceImage;
	if (!faceUrl) return;

	dialogModel.value = m;
	dialogResults.value = [];
	dialogError.value = null;
	dialogFaceImage.value = faceUrl;
	dialogLoading.value = true;
	dialogOpen.value = true;
	bgMode.value = false;

	try {
		const res = await searchByFaceUrl(faceUrl);
		const job: Job = await res.json();

		let finalJob = job;
		if (job.status === "active") {
			finalJob = await pollJob(job.id);
		}

		if (finalJob.status === "noface") {
			dialogError.value = t("finder.dialog.noFace");
		} else if (finalJob.status === "failed") {
			dialogError.value = finalJob.error ?? t("finder.face.searchFailed");
		} else {
			dialogResults.value = (finalJob.predictions ?? [])
				.filter((p) => !(p.platform === m.platform && p.model === m.name))
				.map((p) => withRoomIdentity(p, p.model));
			verifyAll(dialogResults.value);
		}
	} catch (e) {
		dialogError.value = e instanceof Error ? e.message : String(e);
	} finally {
		dialogLoading.value = false;
	}
}
</script>

<template>
	<div class="finder-view flex flex-col gap-5" @paste.capture="onPaste">
		<!-- Header -->
		<header class="page-heading">
			<div>
				<div class="eyebrow">DISCOVER</div>
				<h1>{{ t("finder.title") }}</h1>
				<p class="text-sm text-muted-foreground">
					{{ t("finder.description") }}
				</p>
			</div>
		</header>
		<p class="finder-source">{{ t("ui.sourceHint") }}</p>

		<!-- Tabs -->
		<div
			class="filter-tabs finder-tabs"
			role="tablist"
			:aria-label="t('finder.title')"
		>
			<Button
				v-for="tab in [
					{ key: 'name', label: t('finder.tabs.name') },
					{ key: 'face', label: t('finder.tabs.face') },
				]"
				:key="tab.key"
				variant="ghost"
				class="filter-tab"
				role="tab"
				:aria-selected="activeTab === tab.key"
				:class="{ active: activeTab === tab.key }"
				@click="activeTab = tab.key as 'face' | 'name'"
			>
				{{ tab.label }}
			</Button>
		</div>

		<!-- ── Face Search Panel ── -->
		<div v-if="activeTab === 'face'" class="flex flex-col gap-4">
			<!-- Drop zone -->
			<div
				class="finder-dropzone relative border border-dashed rounded-lg transition-colors"
				:class="
					dragOver
						? 'border-primary bg-primary/5'
						: 'border-border hover:border-primary/50'
				"
				@dragover.prevent="dragOver = true"
				@dragleave="dragOver = false"
				@drop.prevent="onDrop"
			>
				<input
					ref="fileInput"
					type="file"
					accept="image/*"
					:aria-label="t('finder.face.dropzone')"
					:disabled="faceLoading"
					class="finder-file-input"
					@change="onFileInput"
				/>

				<div
					v-if="!previewUrl"
					class="flex flex-col items-center gap-2 py-12 text-muted-foreground"
				>
					<ImageIcon class="w-10 h-10 opacity-40" />
					<p class="text-sm">{{ t("finder.face.dropzone") }}</p>
					<p class="text-xs opacity-60">{{ t("finder.face.dropzoneHint") }}</p>
				</div>

				<div
					v-else
					class="relative flex items-center justify-center p-4 min-h-[160px]"
				>
					<img
						:src="previewUrl"
						class="max-h-48 max-w-full rounded object-contain"
						:alt="faceSource?.type === 'avatar' ? faceSource.name : t('finder.face.dropzone')"
					/>
					<Button
						variant="outline"
						size="icon"
						class="absolute top-2 right-2 w-8 h-8 z-10 bg-background/80 text-xs"
						:disabled="faceLoading"
						:aria-label="t('common.delete')"
						@click.stop="clearFace"
						><X class="size-3"
					/></Button>
				</div>
			</div>

			<p v-if="faceSource?.type === 'avatar'" class="text-sm text-muted-foreground">
				{{ faceSource.name }} · {{ platformLabel(faceSource.platform) }}
			</p>

			<!-- Extracted face preview (after search) -->
			<div
				v-if="faceJobUrls?.faceImage"
				class="flex items-center gap-3 text-sm text-muted-foreground"
			>
				<img
					:src="faceJobUrls.faceImage"
					class="w-12 h-12 rounded object-cover border border-border"
					:alt="t('finder.face.detectedFace')"
				/>
				<span>{{ t("finder.face.detectedFace") }}</span>
			</div>

			<div class="finder-face-submit flex gap-2">
				<Button
					:disabled="!faceSource || faceLoading"
					class="flex-1"
					@click="doFaceSearch"
				>
					<span v-if="faceLoading" class="flex items-center gap-2">
						<Loader2 class="w-4 h-4 animate-spin" />
						{{ t("finder.face.searching") }}
					</span>
					<span v-else>{{ t(faceError && faceSource?.type === 'avatar' ? "ui.retry" : "finder.face.search") }}</span>
				</Button>
			</div>

			<p v-if="faceError" class="view-error" role="alert">{{ faceError }}</p>

			<!-- Face results -->
			<template v-if="faceResults.length > 0">
				<p class="text-sm text-muted-foreground">
					{{ t("finder.face.results", { count: faceResults.length }) }}
				</p>
				<div class="grid grid-cols-[repeat(auto-fill,minmax(240px,1fr))] gap-3">
					<div
						v-for="(p, i) in faceResults"
						:key="i"
						class="flex gap-3 p-3 rounded-lg border border-border hover:border-primary/50 hover:bg-accent/30 transition-colors"
					>
						<a
							:href="p.urls.externalProfile"
							target="_blank"
							rel="noopener noreferrer"
							class="shrink-0"
						>
							<img
								:src="p.urls.faceImage"
								class="w-14 h-14 rounded object-cover border border-border"
								:alt="p.model"
							/>
						</a>
						<div class="flex flex-col min-w-0 flex-1 relative">
							<!-- 平台名固定右上角 -->
							<span
								class="absolute top-0 right-0 text-xs px-1.5 py-0.5 rounded bg-muted text-muted-foreground"
							>
								{{ platformLabel(p.platform) }}
							</span>
							<!-- 主播名 -->
							<a
								:href="p.urls.externalProfile"
								target="_blank"
								rel="noopener noreferrer"
								class="font-semibold text-sm truncate hover:underline pr-16"
								>{{ p.model }}</a
							>
							<div class="text-xs text-muted-foreground mt-0.5">
								{{ genderLabel(p.gender) }}
							</div>
							<div class="text-xs mt-0.5">
								{{ t("finder.card.match")
								}}<span :class="PROBABILITY_COLORS[p.probability] ?? ''">
									{{ probabilityLabel(p.probability) }}
								</span>
								<span class="text-muted-foreground ml-1"
									>({{ p.distance.toFixed(3) }})</span
								>
							</div>
							<div class="text-xs text-muted-foreground mt-0.5">
								{{ t("finder.card.lastSeen") }}{{ formatDate(p.accountSeen) }}
							</div>
							<!-- 录制按钮固定在右下角 -->
							<div class="flex justify-end mt-auto pt-1">
								<template v-if="!p.identity">
									<span class="text-xs text-muted-foreground self-end">{{
										t("finder.card.unsupportedPlatform")
									}}</span>
								</template>
								<template v-else-if="verifyCache.get(p.identity) === 'not_found'">
									<span class="text-xs text-destructive self-end">{{
										t("finder.card.notFound")
									}}</span>
								</template>
								<template v-else-if="verifyCache.get(p.identity) === 'timeout'">
									<Button
										size="sm"
										variant="outline"
										@click="retryVerify(p.identity)"
										>{{ t("ui.retry") }} ·
										{{ t("finder.card.timeout") }}</Button
									>
								</template>
								<template v-else-if="isAdded(p.identity)">
									<span class="text-xs text-muted-foreground self-end">{{
										t("finder.card.added")
									}}</span>
								</template>
								<template v-else>
									<Button
										size="sm"
										variant="outline"
										:disabled="
											addingSet.has(p.identity) ||
											verifyCache.get(p.identity) !== 'exists'
										"
										class="text-xs h-7 px-2"
										@click="addToList(p.identity)"
									>
										{{
											addingSet.has(p.identity)
												? t("finder.card.adding")
												: verifyCache.get(p.identity) === "checking"
													? t("finder.card.verifying")
													: t("ui.addToList")
										}}
									</Button>
								</template>
							</div>
						</div>
					</div>
				</div>
			</template>

			<div
				v-else-if="faceSearched && !faceLoading && !faceError"
				class="text-center text-muted-foreground py-8 text-sm"
			>
				{{ t("finder.face.noResults") }}
			</div>
		</div>

		<!-- ── Name Search Panel ── -->
		<div v-if="activeTab === 'name'" class="flex flex-col gap-4">
			<div class="flex gap-2">
				<Input
					v-model="nameQuery"
					:placeholder="t('finder.name.placeholder')"
					:aria-label="t('finder.tabs.name')"
					class="flex-1"
					@keydown="onNameKeydown"
				/>
				<Button
					:aria-label="t('finder.tabs.name')"
					:disabled="nameQuery.trim().length < 3 || nameLoading"
					@click="doNameSearch"
				>
					<span v-if="nameLoading" class="flex items-center gap-2">
						<Loader2 class="w-4 h-4 animate-spin" />
						{{ t("finder.name.searching") }}
					</span>
					<span v-else><Search class="size-4" /></span>
				</Button>
			</div>

			<p v-if="nameError" class="view-error" role="alert">{{ nameError }}</p>

			<!-- Name results -->
			<template v-if="nameResults.length > 0">
				<p class="text-sm text-muted-foreground">
					{{ t("finder.name.results", { count: nameResults.length }) }}
				</p>
				<div class="grid grid-cols-[repeat(auto-fill,minmax(240px,1fr))] gap-3">
					<article v-for="(m, i) in nameResults" :key="i" class="finder-result">
						<div class="finder-result-main">
							<button
								v-if="m.persons[0]?.urls.faceImage"
								type="button"
								class="w-14 h-14 rounded shrink-0 cursor-pointer focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary"
								:aria-label="t('finder.face.searchAvatar')"
								:title="t('finder.face.searchAvatar')"
								@click="searchFromAvatar(m)"
							>
								<img
									:src="m.persons[0].urls.faceImage"
									class="w-full h-full rounded object-cover border border-border"
									alt=""
								/>
							</button>
							<div
								v-else
								class="w-14 h-14 rounded shrink-0 border border-border bg-muted flex items-center justify-center text-muted-foreground text-xs"
							>
								{{ t("finder.card.noImage") }}
							</div>
							<div class="flex flex-col min-w-0 flex-1 relative">
								<!-- 平台名固定右上角 -->
								<span
									class="absolute top-0 right-0 text-xs px-1.5 py-0.5 rounded bg-muted text-muted-foreground"
								>
									{{ platformLabel(m.platform) }}
								</span>
								<span class="font-semibold text-sm truncate pr-16">{{
									m.name
								}}</span>
								<div class="text-xs text-muted-foreground mt-0.5">
									{{ genderLabel(m.gender) }} ·
									{{ t("finder.card.imageCount", { count: m.faces }) }}
								</div>
								<div class="text-xs text-muted-foreground">
									{{ t("finder.card.firstSeen") }}{{ formatDate(m.firstSeen) }}
								</div>
								<div class="text-xs text-muted-foreground">
									{{ t("finder.card.lastSeenShort")
									}}{{ formatDate(m.lastSeen) }}
								</div>
							</div>
						</div>
						<div class="finder-result-actions">
							<Button
								variant="ghost"
								size="sm"
								:disabled="!m.persons[0]?.urls.faceImage"
								@click="openSimilarDialog(m)"
								>{{ t("finder.tabs.face") }}</Button
							>
							<span
								v-if="!m.identity"
								class="text-xs text-muted-foreground"
								>{{ t("finder.card.unsupportedPlatform") }}</span
							>
							<span
								v-else-if="isAdded(m.identity)"
								class="text-xs text-muted-foreground"
								>{{ t("finder.card.added") }}</span
							>
							<span
								v-else-if="verifyCache.get(m.identity) === 'not_found'"
								class="text-xs text-destructive"
								>{{ t("finder.card.notFound") }}</span
							>
							<Button
								v-else-if="verifyCache.get(m.identity) === 'timeout'"
								size="sm"
								variant="outline"
								@click="retryVerify(m.identity)"
								>{{ t("ui.retry") }}</Button
							>
							<Button
								v-else
								size="sm"
								variant="outline"
								:disabled="
									addingSet.has(m.identity) || verifyCache.get(m.identity) !== 'exists'
								"
								@click="addToList(m.identity)"
								>{{
									addingSet.has(m.identity)
										? t("finder.card.adding")
										: verifyCache.get(m.identity) === "checking"
											? t("finder.card.verifying")
											: t("ui.addToList")
								}}</Button
							>
						</div>
					</article>
				</div>
			</template>

			<div
				v-else-if="nameSearched && !nameLoading && !nameError"
				class="text-center text-muted-foreground py-8 text-sm"
			>
				{{ t("finder.name.noResults") }}
			</div>
		</div>

		<!-- ── Similar Face Dialog ── -->
		<Dialog v-model:open="dialogOpen">
			<DialogContent
				class="p-0 flex flex-col overflow-hidden"
				style="height: 90vh; width: calc(90vh * 16 / 9); max-width: 96vw"
			>
				<!-- Header -->
				<div
					class="flex items-center gap-3 px-5 py-3 border-b border-border shrink-0"
				>
					<img
						v-if="dialogFaceImage"
						:src="dialogFaceImage"
						class="w-8 h-8 rounded object-cover border border-border shrink-0"
						alt=""
					/>
					<DialogTitle class="font-semibold text-sm">{{
						t("finder.dialog.title", { name: dialogModel?.name })
					}}</DialogTitle>
					<DialogDescription class="sr-only">{{
						t("finder.dialog.description")
					}}</DialogDescription>
				</div>

				<!-- Body -->
				<div class="flex flex-1 min-h-0">
					<!-- Left: source model info -->
					<div
						class="w-52 shrink-0 border-r border-border flex flex-col gap-3 p-4"
					>
						<img
							v-if="dialogFaceImage"
							:src="dialogFaceImage"
							class="w-full aspect-square rounded object-cover border border-border"
							alt=""
						/>
						<div v-if="dialogModel" class="flex flex-col gap-1">
							<span class="font-semibold text-sm">{{ dialogModel.name }}</span>
							<span
								class="text-xs px-1.5 py-0.5 rounded bg-muted text-muted-foreground w-fit"
							>
								{{ platformLabel(dialogModel.platform) }}
							</span>
							<span class="text-xs text-muted-foreground">{{
								genderLabel(dialogModel.gender)
							}}</span>
							<span class="text-xs text-muted-foreground">{{
								t("finder.card.imageCount", { count: dialogModel.faces })
							}}</span>
							<a
								:href="dialogModel.urls.externalProfile"
								target="_blank"
								rel="noopener noreferrer"
								class="text-xs text-primary hover:underline mt-1"
								>{{ t("finder.dialog.profile") }}</a
							>
						</div>
						<Button
							variant="outline"
							class="mt-auto flex items-center gap-1.5 text-xs px-2 py-1 w-fit h-auto"
							:class="bgMode ? 'border-primary bg-primary/10 text-primary' : ''"
							@click="bgMode = !bgMode"
						>
							<ImageIcon class="w-3 h-3" />
							{{ t("finder.dialog.bgMode") }}
						</Button>
					</div>

					<!-- Right: results -->
					<div class="flex-1 min-w-0 flex flex-col">
						<!-- Loading -->
						<div
							v-if="dialogLoading"
							class="flex items-center justify-center gap-2 h-full text-muted-foreground text-sm"
						>
							<Loader2 class="w-4 h-4 animate-spin" />
							{{ t("finder.dialog.searching") }}
						</div>

						<!-- Error -->
						<div
							v-else-if="dialogError"
							class="flex items-center justify-center h-full"
						>
							<p class="text-sm text-destructive">{{ dialogError }}</p>
						</div>

						<!-- Results grid -->
						<template v-else-if="dialogResults.length > 0">
							<div
								class="px-4 pt-3 pb-2 text-xs text-muted-foreground shrink-0"
							>
								{{
									t("finder.dialog.results", { count: dialogResults.length })
								}}
							</div>
							<div
								ref="dialogScrollEl"
								class="overflow-y-auto flex-1 px-4 pb-4 scrollbar-overlay"
							>
								<div
									class="grid grid-cols-[repeat(auto-fill,minmax(180px,1fr))] gap-2"
								>
									<div
										v-for="(p, i) in dialogResults"
										:key="i"
										class="flex flex-col rounded-lg border border-border hover:border-primary/50 hover:bg-accent/30 transition-colors overflow-hidden"
									>
										<a
											:href="p.urls.externalProfile"
											target="_blank"
											rel="noopener noreferrer"
										>
											<img
												:src="bgMode ? p.urls.fullImage : p.urls.faceImage"
												:class="[
													'w-full object-cover',
													bgMode ? 'aspect-video' : 'aspect-square',
												]"
												:alt="p.model"
											/>
										</a>
										<div class="flex flex-col gap-1 p-2">
											<div class="flex items-center gap-1 flex-wrap">
												<a
													:href="p.urls.externalProfile"
													target="_blank"
													rel="noopener noreferrer"
													class="font-semibold text-xs truncate hover:underline"
													>{{ p.model }}</a
												>
												<span
													class="text-[10px] px-1 py-0.5 rounded bg-muted text-muted-foreground shrink-0"
												>
													{{ platformLabel(p.platform) }}
												</span>
											</div>
											<div class="text-[10px]">
												{{ t("finder.card.matchShort")
												}}<span
													:class="PROBABILITY_COLORS[p.probability] ?? ''"
													>{{ probabilityLabel(p.probability) }}</span
												>
												<span class="text-muted-foreground ml-1">{{
													p.distance.toFixed(3)
												}}</span>
											</div>
											<template v-if="!p.identity">
												<span
													class="text-[10px] text-muted-foreground text-center mt-0.5"
													>{{ t("finder.card.unsupportedPlatform") }}</span
												>
											</template>
											<template
												v-else-if="verifyCache.get(p.identity) === 'not_found'"
											>
												<span
													class="text-[10px] text-destructive text-center mt-0.5"
													>{{ t("finder.card.notFound") }}</span
												>
											</template>
											<template
												v-else-if="verifyCache.get(p.identity) === 'timeout'"
											>
												<Button
													size="sm"
													variant="outline"
													@click="retryVerify(p.identity)"
													>{{ t("ui.retry") }} ·
													{{ t("finder.card.timeout") }}</Button
												>
											</template>
											<template v-else-if="isAdded(p.identity)">
												<span
													class="text-[10px] text-muted-foreground text-center mt-0.5"
													>{{ t("finder.card.added") }}</span
												>
											</template>
											<template v-else>
												<Button
													size="sm"
													variant="outline"
													:disabled="
														addingSet.has(p.identity) ||
														verifyCache.get(p.identity) !== 'exists'
													"
													class="text-[10px] h-6 px-2 mt-0.5 w-full"
													@click="addToList(p.identity)"
												>
													{{
														addingSet.has(p.identity)
															? t("finder.card.adding")
															: verifyCache.get(p.identity) === "checking"
																? t("finder.card.verifying")
																: t("ui.addToList")
													}}
												</Button>
											</template>
										</div>
									</div>
								</div>
							</div>
						</template>

						<div
							v-else
							class="flex items-center justify-center h-full text-muted-foreground text-sm"
						>
							{{ t("finder.dialog.noResults") }}
						</div>
					</div>
				</div>
			</DialogContent>
		</Dialog>
	</div>
</template>
