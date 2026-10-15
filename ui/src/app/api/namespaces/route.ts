import { namespaces } from "@/lib/gke";
import { mode } from "@/lib/memstore";

// GET: where this UI reads memory. Hosted: the one memstore it was given. Otherwise every memstore- namespace
// on the GKE dev cluster, and whether its memstore is serving.
export async function GET() {
  const m = mode();
  if (m.hosted) return Response.json({ hosted: true, namespaces: [{ namespace: m.label, serving: true }] });
  try {
    return Response.json({ hosted: false, namespaces: await namespaces() });
  } catch (e) {
    return Response.json({ error: `can't list namespaces: ${(e as Error).message}` }, { status: 502 });
  }
}
