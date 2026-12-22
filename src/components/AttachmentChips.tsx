import { type Accessor, Image, Text, View } from "nsh";
import {
  UiBridge,
  type JsBlobRecord,
  type JsFileUriStoreResult,
} from "furifuri-native";

export interface AttachmentChipItem {
  id: string;
  kind: "image" | "file";
  name: string;
  mime: string;
  byteLen: number;
  blobId?: string;
  path?: string;
  previewUrl?: string;
  width?: number | null;
  height?: number | null;
  source: "paste" | "drop" | "screen";
}

export interface AttachmentIngestionNotice {
  added: AttachmentChipItem[];
  warnings: string[];
}

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

function isImageMimeOrName(mime: string, name: string): boolean {
  if (mime.toLowerCase().startsWith("image/")) return true;
  return /\.(png|jpe?g|webp|gif|bmp|tiff?|heic)$/i.test(name);
}

async function resolveMaybePromise<T>(value: T | Promise<T>): Promise<T> {
  return await Promise.resolve(value);
}

function createSafeObjectUrl(file: File): string | undefined {
  try {
    if (typeof URL !== "undefined" && typeof URL.createObjectURL === "function") {
      return URL.createObjectURL(file);
    }
  } catch {
    // Headless or unsupported environments fall back to metadata-only chips.
  }
  return undefined;
}

export function revokeAttachmentPreview(item: AttachmentChipItem): void {
  if (!item.previewUrl || !item.previewUrl.startsWith("blob:")) return;
  try {
    if (typeof URL !== "undefined" && typeof URL.revokeObjectURL === "function") {
      URL.revokeObjectURL(item.previewUrl);
    }
  } catch {
    // Ignore revoke errors during teardown.
  }
}

async function readFileBytes(file: File): Promise<Uint8Array> {
  if (typeof file.bytes === "function") {
    return await file.bytes();
  }
  const buffer = await file.arrayBuffer();
  return new Uint8Array(buffer);
}

async function storeFileInBlobStore(
  file: File,
  source: "paste" | "drop",
): Promise<AttachmentChipItem> {
  const bytes = await readFileBytes(file);
  const mime =
    file.type ||
    (isImageMimeOrName("", file.name) ? "image/png" : "application/octet-stream");
  const record: JsBlobRecord = await resolveMaybePromise(
    UiBridge.storeBlob(bytes, mime),
  );
  const isImage = isImageMimeOrName(record.mime, file.name);
  return {
    id: `${source}-${record.blobId.slice(0, 12)}-${Date.now().toString(36)}`,
    kind: isImage ? "image" : "file",
    name: file.name || `attachment.${record.mime.split("/")[1] ?? "bin"}`,
    mime: record.mime,
    byteLen: record.byteLen,
    blobId: record.blobId,
    path: record.path,
    previewUrl: isImage ? createSafeObjectUrl(file) : undefined,
    width: record.width ?? null,
    height: record.height ?? null,
    source,
  };
}

async function ingestLocalFileUri(
  uri: string,
  mimeHint: string | null,
  source: "paste" | "drop",
  index: number,
  added: AttachmentChipItem[],
  warnings: string[],
): Promise<void> {
  const res: JsFileUriStoreResult = await resolveMaybePromise(
    UiBridge.storeBlobFromFileUri(uri, mimeHint),
  );

  if (res.record) {
    const isImage = isImageMimeOrName(res.record.mime, res.fileName);
    added.push({
      id: `${source}-uri-${index}-${res.record.blobId.slice(0, 12)}-${Date.now().toString(36)}`,
      kind: isImage ? "image" : "file",
      name: res.fileName,
      mime: res.record.mime,
      byteLen: res.record.byteLen,
      blobId: res.record.blobId,
      path: res.record.path,
      width: res.record.width ?? null,
      height: res.record.height ?? null,
      source,
    });
    return;
  }

  if (res.tooLarge) {
    warnings.push(
      `Skipped oversized ${source} file "${res.fileName}" (${formatBytes(res.byteLen)}): ${res.decodedPath}`,
    );
    const mime =
      mimeHint ||
      (isImageMimeOrName("", res.fileName) ? "image/*" : "application/octet-stream");
    added.push({
      id: `${source}-oversize-${index}-${Date.now().toString(36)}`,
      kind: isImageMimeOrName(mime, res.fileName) ? "image" : "file",
      name: res.fileName,
      mime,
      byteLen: res.byteLen,
      path: res.decodedPath,
      source,
    });
    return;
  }

  const label = res.decodedPath || uri;
  warnings.push(
    `Could not store ${source} file "${res.fileName}" (${label}): ${res.error ?? "unknown error"}`,
  );
}

/**
 * Ingests pasted files/URIs from `<Input onPaste>`, persisting image/binary bytes
 * and local `file://` URIs into Rust `BlobStore` without Base64-encoding into JS state.
 */
export async function ingestPastedAttachments(event: {
  files: File[];
  tooLarge: Array<{ name: string; type: string; size: number }>;
  uris: string[];
}): Promise<AttachmentIngestionNotice> {
  const added: AttachmentChipItem[] = [];
  const warnings: string[] = [];
  const handledNames = new Set<string>();

  for (const file of event.files) {
    try {
      const chip = await storeFileInBlobStore(file, "paste");
      added.push(chip);
      if (file.name) handledNames.add(file.name);
    } catch (err) {
      warnings.push(
        `Failed to store pasted file ${file.name || "image"}: ${String(err)}`,
      );
    }
  }

  for (const item of event.tooLarge) {
    warnings.push(
      `Skipped oversized paste "${item.name}" (${formatBytes(item.size)}).`,
    );
  }

  for (let i = 0; i < event.uris.length; i += 1) {
    const uri = event.uris[i];
    try {
      const preLen = added.length;
      await ingestLocalFileUri(uri, null, "paste", i, added, warnings);
      // Avoid duplicate chip if the same file was already delivered in event.files.
      if (added.length > preLen && handledNames.has(added[added.length - 1].name)) {
        added.pop();
      }
    } catch (err) {
      warnings.push(`Failed to store pasted URI ${uri}: ${String(err)}`);
    }
  }

  return { added, warnings };
}

/**
 * Ingests dropped files/URIs/links from `<View onFileDrop>`, storing local `file://`
 * URIs in Rust `BlobStore` with cross-platform path decoding and size validation.
 */
export async function ingestDroppedAttachments(event: {
  uris: string[];
  mimeTypes: string[];
  files: Array<{
    file: File | null;
    name: string;
    type: string;
    size: number;
    status: "read" | "tooLarge";
  }>;
  links: string[];
}): Promise<AttachmentIngestionNotice> {
  const added: AttachmentChipItem[] = [];
  const warnings: string[] = [];
  const handledNames = new Set<string>();

  for (const entry of event.files) {
    if (entry.status === "tooLarge" || !entry.file) {
      warnings.push(
        `Dropped file "${entry.name}" was too large (${formatBytes(entry.size)}).`,
      );
      continue;
    }
    try {
      const chip = await storeFileInBlobStore(entry.file, "drop");
      added.push(chip);
      handledNames.add(entry.name);
    } catch (err) {
      warnings.push(`Failed to store dropped file ${entry.name}: ${String(err)}`);
    }
  }

  // Native macOS/Windows file drops deliver `uris` (often with empty `files`); ingest via Rust BlobStore.
  for (let i = 0; i < event.uris.length; i += 1) {
    const uri = event.uris[i];
    const mimeHint = event.mimeTypes[i] || null;
    try {
      const preLen = added.length;
      await ingestLocalFileUri(uri, mimeHint, "drop", i, added, warnings);
      if (added.length > preLen && handledNames.has(added[added.length - 1].name)) {
        added.pop();
      }
    } catch (err) {
      warnings.push(`Failed to store dropped URI ${uri}: ${String(err)}`);
    }
  }

  for (let i = 0; i < event.links.length; i += 1) {
    const link = event.links[i];
    added.push({
      id: `drop-link-${i}-${Date.now().toString(36)}`,
      kind: "file",
      name: link,
      mime: "text/uri-list",
      byteLen: 0,
      path: link,
      source: "drop",
    });
  }

  return { added, warnings };
}

export interface AttachmentChipsProps {
  items: Accessor<AttachmentChipItem[]>;
  onRemove: (id: string) => void;
  testIDPrefix?: string;
}

/**
 * Compact attachment chip list showing BlobStore metadata (short blobId, size,
 * dimensions) and native thumbnail previews without Base64 strings.
 */
export function AttachmentChips(props: AttachmentChipsProps) {
  const prefix = props.testIDPrefix ?? "attachment";

  return (
    <View testID={`${prefix}-chips-list`} class="flex-row flex-wrap gap-2">
      {() =>
        props.items().map((item, idx) => {
          const shortBlob = item.blobId ? `blob:${item.blobId.slice(0, 8)}` : item.source;
          const dims =
            item.width && item.height ? ` · ${item.width}×${item.height}` : "";
          const sizeLabel = item.byteLen > 0 ? ` · ${formatBytes(item.byteLen)}` : "";

          return (
            <View
              testID={`${prefix}-chip-${idx}`}
              class="flex-row items-center gap-2 px-2.5 py-1.5 rounded-md bg-secondary border border-border"
            >
              {item.previewUrl ? (
                <Image
                  src={item.previewUrl}
                  class="w-6 h-6 rounded object-cover"
                />
              ) : null}
              <View class="gap-0.5">
                <Text class="text-secondary-foreground text-xs font-medium">
                  {item.name}
                </Text>
                <Text class="text-muted-foreground text-[11px]">
                  {`${shortBlob}${sizeLabel}${dims}`}
                </Text>
              </View>
              <View
                testID={`${prefix}-chip-remove-${idx}`}
                class="px-1.5 py-0.5 rounded bg-background/70"
                onPress={() => props.onRemove(item.id)}
              >
                <Text class="text-muted-foreground text-xs">×</Text>
              </View>
            </View>
          );
        })
      }
    </View>
  );
}
