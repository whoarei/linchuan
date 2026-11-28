<script setup lang="ts">
import { computed, onUnmounted, ref, watch } from "vue";
import { Download, File, FileArchive, Image as ImageIcon, LayoutGrid, List, X } from "lucide-vue-next";
import { address, token } from "./api";
import { REQUEST_TIMEOUT_MS } from "./request";
import { scanSize, type ScanAttachment } from "./scan";

const props = defineProps<{ files: ScanAttachment[]; editable?: boolean; busy?: boolean }>();
const emit = defineEmits<{ remove: [id: string] }>();
const mode = ref<"grid" | "list">("grid");
const thumbnails = ref<Record<string, string>>({});
const fileIds = computed(() => props.files.map((file) => file.id).join(","));
const raster = /^image\/(png|jpeg|gif|webp|bmp|avif)$/;

function icon(file: ScanAttachment) {
  if (file.mime.startsWith("image/")) return ImageIcon;
  return file.mime === "application/zip" ? FileArchive : File;
}

async function thumbnail(file: ScanAttachment, signal: AbortSignal) {
  const response = await fetch(file.href || address() + file.previewPath, {
    signal,
    headers: file.href ? {} : { Authorization: `Bearer ${token()}` },
  });
  if (!response.ok) return;
  const blob = await response.blob();
  const original = URL.createObjectURL(blob.slice(0, blob.size, file.mime));
  try {
    const image = new Image();
    image.src = original;
    await image.decode();
    if (signal.aborted || !image.naturalWidth || !image.naturalHeight) return;
    const scale = Math.min(1, 320 / Math.max(image.naturalWidth, image.naturalHeight));
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(image.naturalWidth * scale));
    canvas.height = Math.max(1, Math.round(image.naturalHeight * scale));
    const context = canvas.getContext("2d");
    if (!context) return;
    context.drawImage(image, 0, 0, canvas.width, canvas.height);
    const preview = await new Promise<Blob | null>((resolve) => canvas.toBlob(resolve, "image/png"));
    if (preview && !signal.aborted) thumbnails.value[file.id] = URL.createObjectURL(preview);
  } finally {
    URL.revokeObjectURL(original);
  }
}

watch([mode, fileIds], async ([layout], _, onCleanup) => {
  const ids = new Set(props.files.map((file) => file.id));
  for (const [id, url] of Object.entries(thumbnails.value)) {
    if (ids.has(id)) continue;
    URL.revokeObjectURL(url);
    delete thumbnails.value[id];
  }
  if (layout !== "grid") return;
  const controller = new AbortController();
  onCleanup(() => controller.abort());
  for (const file of props.files) {
    if (controller.signal.aborted) break;
    if (!raster.test(file.mime) || file.size > 32 * 1024 * 1024 || thumbnails.value[file.id]) continue;
    const request = new AbortController();
    const abort = () => request.abort();
    controller.signal.addEventListener("abort", abort);
    const timer = setTimeout(abort, REQUEST_TIMEOUT_MS);
    try {
      await thumbnail(file, request.signal);
    } catch {
      // The file icon remains available for unreadable images.
    } finally {
      clearTimeout(timer);
      controller.signal.removeEventListener("abort", abort);
    }
  }
}, { immediate: true });

onUnmounted(() => {
  for (const url of Object.values(thumbnails.value)) URL.revokeObjectURL(url);
});
</script>

<template>
  <div class="scan-file-options" role="group" aria-label="文件显示方式">
    <button class="secondary" type="button" :aria-pressed="mode === 'grid'" @click="mode = 'grid'"><LayoutGrid :size="14" />图标</button>
    <button class="secondary" type="button" :aria-pressed="mode === 'list'" @click="mode = 'list'"><List :size="14" />列表</button>
  </div>
  <ul :class="mode === 'grid' ? 'file-grid' : 'scan-list'">
    <li v-for="file in files" :key="file.id">
      <component
        :is="file.href ? 'a' : 'div'"
        class="scan-file-link"
        :href="file.href"
        :aria-label="file.href ? `下载 ${file.name}` : undefined"
        :download="file.href ? '' : undefined"
      >
        <div class="file-art" aria-hidden="true">
          <img v-if="mode === 'grid' && thumbnails[file.id]" :src="thumbnails[file.id]" alt="" />
          <component :is="icon(file)" v-else :size="mode === 'grid' ? 34 : 19" />
        </div>
        <span class="file-description"><strong>{{ file.name }}</strong><small>{{ scanSize(file.size) }}</small></span>
        <Download v-if="file.href && mode === 'list'" :size="18" />
      </component>
      <button v-if="editable" class="icon-button remove-file" type="button" :disabled="busy" :aria-label="`移除 ${file.name}`" @click="emit('remove', file.id)"><X :size="15" /></button>
    </li>
  </ul>
</template>

<style scoped>
.scan-file-options {
  display: flex;
  justify-content: flex-end;
  gap: 6px;
  margin-top: 8px;
}
.scan-file-options button[aria-pressed="true"] {
  color: #325abc;
  background: #edf3ff;
  border-color: #cddcf9;
}
.file-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(104px, 1fr));
  gap: 10px;
  list-style: none;
  padding: 0;
  margin: 8px 0 0;
}
.file-grid > li {
  position: relative;
  min-width: 0;
  border: 1px solid #e4eaf5;
  border-radius: 10px;
}
.file-grid .scan-file-link {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  padding: 8px;
  gap: 6px;
}
.file-art {
  display: grid;
  place-items: center;
  color: #5773a7;
}
.file-grid .file-art {
  height: 76px;
  border-radius: 6px;
  background: #edf3ff;
  overflow: hidden;
}
.file-art img {
  width: 100%;
  height: 76px;
  object-fit: contain;
}
.file-description {
  min-width: 0;
  overflow-wrap: anywhere;
}
.file-description strong,
.file-description small {
  display: block;
}
.file-description small {
  color: #536986;
}
.file-grid .remove-file {
  position: absolute;
  top: 9px;
  right: 9px;
  background: #fff;
}
</style>
