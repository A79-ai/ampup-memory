---
name: aws-marketplace-e2e
description: Test the AWS self-hosted install end to end as a buyer does it, from the AWS Marketplace listing to Claude Code writing memory to the engine in the buyer's account. Use for any change to the CloudFormation template, its bootstrap function, the engine's AWS platform, Marketplace fulfilment or the Billing page's Run in my AWS account, and when asked to "test the Marketplace install", "retest from Billing" or "launch the stack".
---

# AWS Marketplace install, end to end

Run the whole flow every time, from the listing. A retest from the Billing page's Launch stack link alone skips subscribe and fulfilment. Drive the buyer's steps in the person's real Chrome (Claude in Chrome), through the product's pages and links only: never a hand-edited URL or form field. When a step breaks, fix the product and run the flow again. Don't route around it.

`tools/dev/aws-marketplace-e2e/run.sh` holds the seller-side steps and pass/fail gates. It needs the aws CLI signed in to the seller account, 529589819751. Report each step below as PASS or FAIL, with what you saw.

| # | Step | Where | Pass when |
|---|---|---|---|
| 0 | Preflight | `run.sh preflight <org>` | Every offered region's template is published with the same engine build. The stack name `ampup-memory-<org>` is free in the region you'll launch in. |
| 1 | Private offer | `run.sh offer` | A $0 offer is released to the test buyer. |
| 2 | Accept | Chrome: the listing → **View purchase options** → the offer, then tick the Committed credits dimension (1 unit), fill the contact email and company, and click **Accept offer**. Then `run.sh agreement <offer>`. | The agreement is ACTIVE and still ACTIVE 30 s later. |
| 3 | Set up your account | Chrome: the same page, **Set up your account**. | The console's sign-up page opens: a new buyer gets **Create my org**, and a returning account gets "Your org … is set up on your AWS contract". |
| 4 | Contract on Billing | Chrome: **Run in my AWS account** → sign in → Billing. | The AWS Marketplace commitment shows the new term (1,000,000 credits a unit, today to a month on; every ACTIVE agreement of the account counts, so a second $0 run shows 2 units), and there's no "ingestion stopped" banner. |
| 5 | Launch stack | Chrome: pick a region (leave the default the first time), then **Get my Launch stack link** → **Launch stack** → tick the IAM acknowledgement → **Create stack**. Change nothing else. | The stack is created. |
| 6 | Stack | `run.sh stack <org> <region>` (about 35 min: run it in the background) | CREATE_COMPLETE. On failure the reason (KubeEngine's names pod state, restarts and the engine's error) is the bug to fix. |
| 7 | Engine sign-in | `run.sh engine <Url output> <org>` | The engine serves the org, and the identity provider offers sign-in to it (as the client asks: no `resource`). |
| 8 | Claude Code | The person types `/ampup-memory:login <Url>` in Claude Code (a slash command, not a shell command). Then write a memory (remember_memory) and search for it. | Signed in to the org, and the memory written is found. |

## What the earlier runs taught

- **Test buyer.** It is the seller account itself (529589819751, on the listing's allowlist), already signed in to the Chrome console at `529589819751-…us-east-1.console.aws.amazon.com`.
- **Use $0 offers.** Paid offers to that account are TERMINATED by AWS seconds after acceptance, with "invalid payment instrument". A paid agreement there was also CANCELLED on a failed scheduled charge, which ended the org's commitment and stopped ingestion. `search-agreements` gives no reason; AWS's email to the buyer (from no-reply@marketplace.aws) does.
- **The offers table** lists every offer for the account, old ones too: select the one `run.sh offer` printed. When the account already holds an agreement, the page opens on **Purchased offers** ("Existing subscription detected"): switch to **Available to purchase offers** to find the new one. The contact email and company are required in practice (kept from the last purchase).
- **Set up your account** is missed by find tools. Take a screenshot and click it by coordinate. It opens a new tab.
- **One buyer account is one customer.** Accepting again from 529589819751 puts the org it registered before (aws_e2e) on the new contract, with no Create my org form. Testing a brand-new org needs another allowlisted buyer account, or an operator clearing this account's registration.
- **Publish to every region.** The Billing page offers us-east-1 and us-east-2 (`AWS_BYOC_REGIONS`), and us-east-1 is its default. Republish both with the same engine build: copy the staging build of merged main into ECR `ampup-memory/engine`, then run `publish.sh <bucket>[-<region>] memstore/latest/ EngineImage=…`. `preflight` catches a stale region.
- **Stack names.** One stack per org per region: `ampup-memory-<org>`. A failed stack (ROLLBACK_COMPLETE) keeps its name until deleted. Anything global (CloudFront) must not be named after the stack alone: the same org's stack in a second region has the same name. Its VPC origin is `ampup-memory-<stack id>-engine` since 2026-12-12, after a second region's install failed on `<stack>-engine` already existing. Glue databases are per install (`ms<stack id>_memory_*`), so a reinstall in the same account no longer reads an old install's tables.
- **Waiting.** Foreground `sleep` is blocked. Wait on long steps with a background command or Monitor, and send the person a push notification when the stack finishes if they asked.

## Offering it to a customer

The listing is Limited: only accounts on its allowlist can open it.

1. Get the 12-digit ID of the AWS account they will install into. Add it to the allowlist in the Marketplace Management
   Portal (Products, Server, AmpUp Memory, Update visibility). `run.sh offer` warns while it isn't on the list.
2. `run.sh offer --buyer <acct> --price <usd> --name "AmpUp Memory for <customer>" --expires <YYYY-MM-DD>`. Add
   `--dry-run` first to see the change set without creating anything.
3. Send them `https://aws.amazon.com/marketplace/pp/prodview-zsfmwg2ecrhzg`. Signed in to that account, they choose View
   purchase options, then the offer, then Accept, Set up your account and Launch.
