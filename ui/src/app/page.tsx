import { Browser } from "@/components/browser";
import { Session } from "@/components/session";

export default function Home() {
  return (
    <Session>
      <Browser />
    </Session>
  );
}
