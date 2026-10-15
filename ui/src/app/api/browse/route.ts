import { guard } from "@/lib/gateway";
import { memstore, selection } from "@/lib/memstore";

// POST {ns, op, path?, id?, limit?, after?, sel?}: memstore's /browse for the selected org or team.
export async function POST(req: Request) {
  const refused = await guard(req);
  if (refused) return refused;
  const b = await req.json().catch(() => ({}));
  const { op, path, id, limit, after } = b ?? {};
  return memstore(req, b?.ns, "/browse", { body: { op, path, id, limit, after }, sel: selection(b?.sel) });
}
