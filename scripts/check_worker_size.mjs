import { readFile } from "node:fs/promises";

// Wrangler --outfile writes the multipart request body used for deployment.
const body = await readFile(process.argv[2]);
const firstLine = body.subarray(0, body.indexOf("\r\n")).toString();
if (!firstLine.startsWith("--")) throw new Error("Invalid Wrangler upload boundary");
const request = new Response(body, {
  headers: { "Content-Type": `multipart/form-data; boundary=${firstLine.slice(2)}` },
});
const parts = await request.formData();
const metadataPart = parts.get("metadata");
const metadata = JSON.parse(typeof metadataPart === "string" ? metadataPart : await metadataPart.text());
if (!parts.has(metadata.main_module)) throw new Error("Missing Worker entry module");

let bytes = 0;
for (const [name, part] of parts) {
  if (name === "metadata") continue;
  bytes += typeof part === "string" ? Buffer.byteLength(part) : part.size;
}
console.log(`Worker upload: ${bytes} bytes uncompressed (limit: 64 MiB)`);
if (bytes > 64 * 1024 * 1024) {
  console.error("::error::Uncompressed Worker upload exceeds 64 MiB");
  process.exitCode = 1;
}
