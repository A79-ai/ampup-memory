import { namespaces } from "@/lib/gke";

// GET: every memstore- namespace on the GKE dev cluster, and whether its memstore is serving.
export async function GET() {
  try {
    return Response.json({ namespaces: await namespaces() });
  } catch (e) {
    return Response.json({ error: `can't list namespaces: ${(e as Error).message}` }, { status: 502 });
  }
}
