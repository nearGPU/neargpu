# Your First Rented GPU

Ask a question on your Mac, and nearGPU rents a GPU at [RunPod](https://www.runpod.io), runs an open-weights model on it, and brings you the answer. Two minutes after the last answer, it deletes the GPU again. This guide sets that up, without a server of your own.

You need a Mac with Apple silicon, [Homebrew](https://brew.sh), a payment card and 4 GB of free disk space. The longest wait is an upload of 2.5 GB. It took 18 minutes on our line, which sends 18 Mbit per second, and the next steps don't have to wait for it.

---

## What It Costs

| What          | Price                                                                                                                                                             |
| :------------ | :---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| RunPod        | $10 to begin with. You can't pay in less, and you don't get back what is left. For a prepaid card, RunPod advises at least $100                                   |
| Each start    | 1 to 3 cents in our tests, with a few questions and the two minutes of waiting at the end. One that hangs costs less than 25 cents                                |
| Cloudflare R2 | Nothing for up to 10 GB in the whole account, but it asks for a payment method. Each further GB costs about 2 cents a month. Loading the model from there is free |

You pay RunPod for every minute in which the machine exists, also while it waits for your next question. The most expensive GPU in this guide costs $0.89 an hour, or 1.5 cents a minute. Three things keep a forgotten one from costing much:

- With the settings of this guide, nearGPU deletes the machine after two minutes without a question, and rents only one at a time.
- If your Mac sleeps or goes offline, or if you stop nearGPU, the machine notices it and ends by itself a few minutes later.
- RunPod works with credit that you pay in beforehand. If you leave its **Auto-Pay** off, it can't take more than that.

We have rented these four GPUs with nearGPU, on 31 December 2026 and 1 January 2027, for the model of this guide:

| GPU                           | Price per hour | First word, GPU not rented yet | First word, GPU running | Speed                     |
| :---------------------------- | :------------- | :----------------------------- | :---------------------- | :------------------------ |
| RTX A4000, 16 GB              | $0.25          | 70 seconds                     | not measured            | 103 tokens per second     |
| RTX A5000, 24 GB              | $0.27          | 46 seconds                     | 0.2 seconds             | 164 tokens per second     |
| RTX PRO 4000 Blackwell, 24 GB | $0.57          | 29 and 40 seconds              | 0.1 seconds             | 167–192 tokens per second |
| A40, 48 GB                    | $0.59          | 51 seconds                     | 0.2 seconds             | 159 tokens per second     |

Before a machine can answer, it loads nearGPU's worker, the software that runs the model there. That is 2.7 GB, and each of these machines already had a part of it. A machine that has to load all of it takes longer, and we haven't measured that yet.

## How It Fits Together

- **Your Mac** runs three programs. The Control Plane keeps the lists of models, GPUs and keys. The Gateway takes your questions and rents the GPU. The tunnel gives the Gateway an address on the internet, because the rented machine has to reach it. There, too, the Gateway works only for someone with your keys.
- **The rented machine,** which RunPod calls a Pod, runs the worker. It loads the model and connects to your Gateway.
- **A bucket** at Cloudflare R2 holds the model, because the rented machine can't read files on your Mac.

Your questions and the answers go through Cloudflare's tunnel, and a machine at RunPod works on them. So both companies could read them. The machine also gets two of your keys: the read-only one for the bucket, and `GATEWAY_CLUSTER_TOKEN`, with which it joins your Gateway. Whoever has access to your Pods at RunPod can read these two.

## 1. Get the Programs and a File for Your Keys

Install nearGPU, the program for the tunnel, and Bun, which runs the Control Plane:

```bash
brew install neargpu/tap/ngpu cloudflared bun
```

The Control Plane comes from the repository, in the version that Homebrew has just installed:

```bash
git clone --depth 1 --branch "v$(brew list --versions ngpu | awk '{print $NF}')" https://github.com/nearGPU/neargpu.git
cd neargpu
bun install --frozen-lockfile
```

What Git says about a "detached HEAD" is fine, and so is what Bun says about a "free mode". Stay in this folder for all commands that follow.

Now create a file for your keys. Do this only once, because it would replace the keys in it:

```bash
(umask 077; mkdir -p .data/rented; cat > .data/rented/env <<EOF
# From Cloudflare (step 2)
export R2_BUCKET=
export R2_ENDPOINT=
export R2_WRITE_KEY_ID=
export R2_WRITE_SECRET=
export R2_READ_KEY_ID=
export R2_READ_SECRET=

# From RunPod (step 3)
export RUNPOD_API_KEY=

# Leave these as they are
export INTERNAL_CONTROL_SECRET=$(openssl rand -hex 32)
export GATEWAY_CLUSTER_TOKEN=$(openssl rand -hex 32)
export BETTER_AUTH_SECRET=$(openssl rand -hex 32)
export PROVIDER_CREDENTIALS_KEY=$(openssl rand -hex 32)
export OPERATOR_PASSWORD=$(openssl rand -hex 16)
export SEED_LOCAL_DEFAULTS=0
export DATABASE_URL="$PWD/.data/rented/db"
export NGPU_CONFIG_PATH="$PWD/.data/rented/ngpu.json"
export WORKER_JOIN_TIMEOUT_SEC=900
export COLD_START_TIMEOUT_SEC=900
EOF
)
open -e .data/rented/env
```

The last command opens the file in an editor. Keep it open until the end of step 3: steps 2 and 3 say what goes behind each `=`, without a space. Only your account on this Mac can read the file, and Git ignores it.

## 2. Make a Bucket for the Model

1. Log in to [Cloudflare](https://dash.cloudflare.com) or sign up, and open **Storage & databases > R2 > Overview**. Complete the checkout, which asks for a payment method.
2. Choose **Create bucket**, give it a name, and leave the rest as it is. The name goes behind `R2_BUCKET=`.
3. Go back to the overview page and choose **Manage** next to **API Tokens**. Create two tokens with **Create Account API token**. For both, choose **Apply to specific buckets only** and then your bucket, because the form begins with all buckets:

   | Permission              | Where its two values go              | Who uses it                                              |
   | :---------------------- | :----------------------------------- | :------------------------------------------------------- |
   | **Object Read & Write** | `R2_WRITE_KEY_ID`, `R2_WRITE_SECRET` | Your Mac, to upload the model                            |
   | **Object Read only**    | `R2_READ_KEY_ID`, `R2_READ_SECRET`   | The rented machine, to load it. It can't change anything |

4. After each token, copy the **Access Key ID** and the **Secret Access Key** into the file right away. Cloudflare shows the secret only once. You don't need the **Token value**.
5. The same page shows the address for `R2_ENDPOINT=`. It looks like `https://<account ID>.r2.cloudflarestorage.com`, without the name of the bucket.

## 3. Get Credit and a Key at RunPod

1. Sign up at [RunPod](https://console.runpod.io) and open [Billing](https://console.runpod.io/user/billing).
2. Choose **Other** and enter 10. The form begins with $200, and it once went back to that while we filled it in. So check the amount again before you pay, and leave **Auto-Pay** off.
3. Open [Credentials](https://console.runpod.io/user/credentials) and choose **API Keys**, then **Create API Key**. This works only after you have paid.
4. Give the key a name, open **Developer API**, and tick **Read** and **Write** for **Pods**. Leave the rest empty, because nearGPU needs nothing else. The key ends after a month if you don't choose another time.
5. Choose **Create**, and put the key behind `RUNPOD_API_KEY=`. RunPod shows it only once, too.

Save the file and close it, because later steps add lines to it. Then load it and look for values that are still missing:

```bash
. .data/rented/env
grep '=$' .data/rented/env
```

The second command must print nothing. If it prints a line, the value there is missing. Open the file again with `open -e .data/rented/env`, add the value, save and close the file, and run both commands once more.

## 4. Copy the Model into the Bucket

Download Qwen3 4B:

```bash
mkdir -p .data/models
curl -fL -C - -o .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  https://huggingface.co/unsloth/Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen3-4B-Instruct-2507-Q4_K_M.gguf
```

Upload it to your bucket:

```bash
AWS_ENDPOINT_URL="$R2_ENDPOINT" AWS_REGION=auto \
AWS_ACCESS_KEY_ID="$R2_WRITE_KEY_ID" AWS_SECRET_ACCESS_KEY="$R2_WRITE_SECRET" \
  neargpu-node-agent seed-s3 .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  "s3://$R2_BUCKET/Qwen3-4B-Instruct-2507-Q4_K_M.gguf"
```

The names begin with `AWS_`, because R2 works like Amazon's storage.

While it runs, go on with step 5 in a new terminal. The upload shows no progress. After `uploading sharded model weights`, the next line comes at the end: `successfully seeded model weights & manifest to S3`. If it breaks off, run it again. It then starts from the beginning.

## 5. Start nearGPU

Three programs have to run, each in a terminal of its own. Open every new terminal in the folder `neargpu`.

In the first one, see that the ports of these programs are free. This command must print nothing:

```bash
lsof -nP -iTCP:8080 -iTCP:8081 -iTCP:3001 -sTCP:LISTEN
```

If it names a program, end that one before you go on. The tunnel opens port 8080 to the whole internet, whatever runs there.

**The tunnel** comes first:

```bash
cloudflared tunnel --url http://127.0.0.1:8080
```

It prints an address such as `https://four-random-words.trycloudflare.com`. Open the next terminal and add your address to the file. To do so, replace the one in this command:

```bash
echo 'export GATEWAY_PUBLIC_CONTROL_URL=https://four-random-words.trycloudflare.com' >> .data/rented/env
```

**The Control Plane** starts in the same terminal. It is ready when it says `listening on http://127.0.0.1:3001`:

```bash
. .data/rented/env
bun run control-plane:start
```

**The Gateway** needs a third one. It is ready when it says `gateway listening`, followed by the address of your tunnel:

```bash
. .data/rented/env
neargpu-gateway
```

Now open one more terminal, for your own commands. Check that the Gateway can be reached through the tunnel:

```bash
. .data/rented/env
curl "$GATEWAY_PUBLIC_CONTROL_URL/health"
```

```text
{"status":"ok","service":"neargpu-gateway"}
```

`Could not resolve host` means that the address is still too new. Wait a minute and try again. If that doesn't help, compare the address in the file with the one of the tunnel. After a correction, restart the Gateway: press Ctrl+C in its terminal and repeat its two commands.

## 6. Say What to Rent

Create your account. It exists only in your own Control Plane, so nobody sends mail to the address:

```bash
ngpu login --sign-up --email you@example.com \
  --password "$OPERATOR_PASSWORD" --cluster-token "$GATEWAY_CLUSTER_TOKEN"
```

Add RunPod, with the bucket's read-only key for the rented machine:

```bash
ngpu providers add --id runpod --name RunPod --kind runpod \
  --endpoint-url https://api.runpod.io/v2 --region global \
  --api-key "$RUNPOD_API_KEY" \
  --s3-endpoint-url "$R2_ENDPOINT" --s3-region auto \
  --s3-access-key-id "$R2_READ_KEY_ID" --s3-secret-access-key "$R2_READ_SECRET"
```

Add the model:

```bash
ngpu models push --id qwen3-4b --name "Qwen3 4B" --skip-seed \
  --s3-uri "s3://$R2_BUCKET/Qwen3-4B-Instruct-2507-Q4_K_M.gguf" \
  --vram-mb 8192 --context-length 16384
```

`--vram-mb` says how much GPU memory the model needs. `--context-length` says how many tokens there are for all questions and answers that run at the same time.

Say which GPUs it may use. nearGPU tries them from left to right and rents the first one that RunPod has. Name several, because the cheap ones are often sold out:

```bash
ngpu deployments create --id first-gpu --model qwen3-4b --provider runpod \
  --instance-type "NVIDIA RTX A4000" \
  --fallback-instance-types "NVIDIA RTX A5000,NVIDIA RTX PRO 4000 Blackwell,NVIDIA A40,NVIDIA L4,NVIDIA RTX PRO 4500 Blackwell,NVIDIA GeForce RTX 4090" \
  --max-replicas 1 --max-concurrent 4 --idle-timeout 120
```

On 1 January 2027, their prices went from $0.25 to $0.89 an hour, in this order. [RunPod's price list](https://www.runpod.io/pricing) has the prices of today.

The last line limits the cost: `--max-replicas 1` allows one machine at a time, and `--idle-timeout 120` ends it after 120 seconds without a question. With a longer time, it also runs on for longer when your Mac goes to sleep.

Create an API key for your questions and add it to the file:

```bash
echo "export NGPU_KEY=$(ngpu keys create --name first-gpu --models qwen3-4b | tail -1)" >> .data/rented/env
. .data/rented/env
ngpu keys list
```

The list shows the key `first-gpu` with `models=qwen3-4b`. Up to here, nothing has been rented.

## 7. Ask the First Question

Wait until the upload of step 4 is finished. Then run it again with the read-only key. It costs nothing and shows whether a rented machine will find the whole model:

```bash
AWS_ENDPOINT_URL="$R2_ENDPOINT" AWS_REGION=auto \
AWS_ACCESS_KEY_ID="$R2_READ_KEY_ID" AWS_SECRET_ACCESS_KEY="$R2_READ_SECRET" \
  neargpu-node-agent seed-s3 .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  "s3://$R2_BUCKET/Qwen3-4B-Instruct-2507-Q4_K_M.gguf"
```

Go on only if it says `sharded model weights already present in S3`. If it ends with `AccessDenied` instead, repeat the upload of step 4 to find out why:

- If that uploads the model, the first upload wasn't complete. Run the check again afterwards.
- If that says `already present`, the model is there, but the read-only token can't read it. It may be for another bucket. Create a new one as in step 2, and add RunPod again, as the [last table](#if-something-goes-wrong) says for `401`.

**The next command rents a GPU.** In our tests, the first word came after 30 to 70 seconds. If the machine can't load the model, RunPod starts its worker again up to three times, and then you get an error. In our test with a missing file, it came a minute and a half after the question. If the machine only hangs, nearGPU gives up after 15 minutes. If you press Ctrl+C before the answer comes, that ends only the question: the machine starts all the same, and goes two minutes later. To get rid of it at once, restart the Gateway as in step 5.

```bash
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $NGPU_KEY" -H "Content-Type: application/json" \
  -d '{"model": "qwen3-4b", "stream": true, "messages": [{"role": "user", "content": "What does a heat pump do? Answer in two sentences."}]}'
```

While the machine starts, you see only lines with `: keepalive`. Then the answer comes in small pieces, each in a line with `data:`. To see what happens meanwhile, open another terminal:

```bash
. .data/rented/env
ngpu fleet
```

```text
Warm workers: 0 | Standby nodes: 0 | Cloud machines: 1
  [cloud]   k7x2m9 provider=runpod instanceType="NVIDIA RTX PRO 4000 Blackwell" state=starting model=qwen3-4b worker=wrk-7f2c...
  [failed]  model=qwen3-4b provider=runpod instanceType="NVIDIA RTX A4000" 9s ago: 400 Bad Request: There are no longer any instances available with the requested specifications. Please refresh and try again.
  [failed]  model=qwen3-4b provider=runpod instanceType="NVIDIA RTX A5000" 8s ago: 400 Bad Request: There are no longer any instances available with the requested specifications. Please refresh and try again.
```

Here, the first two GPUs were sold out, and the third one is starting.

Ask again within two minutes, this time for the answer in one piece. It comes at once, because the GPU is still there:

```bash
curl http://127.0.0.1:8080/v1/chat/completions \
  -H "Authorization: Bearer $NGPU_KEY" -H "Content-Type: application/json" \
  -d '{"model": "qwen3-4b", "messages": [{"role": "user", "content": "And what does a fridge do? Answer in two sentences."}]}'
```

## 8. See That the GPU Is Gone

Ask nothing for two minutes. Then look again:

```bash
ngpu fleet
```

```text
Warm workers: 0 | Standby nodes: 0 | Cloud machines: 0
```

The lines with `[failed]` from the last start stay in the list. What counts is `Cloud machines: 0`.

Look at RunPod's [list of Pods](https://console.runpod.io/pods) as well, because that is what you pay for. There must be no Pod called `ngpu-qwen3-4b-first-gpu`. If it is still there five minutes after the last answer, delete it yourself, whatever `ngpu fleet` says. After a few minutes, [Billing](https://console.runpod.io/user/billing) shows what the machine has cost.

With your next question, nearGPU rents a new one.

## 9. Stop, Start Again, Clean Up

- **Stop:** press Ctrl+C in the three terminals. If a GPU is still running then, it ends by itself. In our test, it was gone after 136 seconds.
- **Start again:** repeat step 5. The tunnel has a new address each time, and the last one in the file counts. Everything from step 6 is still there. If `ngpu` asks for a login, repeat that command without `--sign-up`.
- **After your Mac has slept:** repeat the check with `/health` from step 5. If it doesn't get the same answer, stop and start again.
- **Clean up:** delete the API key at RunPod. At Cloudflare, delete the two tokens, and then the bucket: its **Settings** have **Empty** and **Delete**, in this order. After that, delete the folder `neargpu`.

`brew upgrade` also renews `ngpu`. Then bring the folder to the same version before you start again:

```bash
git fetch --depth 1 origin tag "v$(brew list --versions ngpu | awk '{print $NF}')"
git checkout "v$(brew list --versions ngpu | awk '{print $NF}')"
bun install --frozen-lockfile
```

## If Something Goes Wrong

Before the first question, nothing has been rented yet:

| What you see                                                                | What it means                                   | What to do                                                                 |
| :-------------------------------------------------------------------------- | :---------------------------------------------- | :------------------------------------------------------------------------- |
| `Unauthorized`, `AccessDenied` or `SignatureDoesNotMatch` during the upload | R2 doesn't accept the key                       | Compare the file with step 2. Each token has its own ID and its own secret |
| `Address already in use`, or `Is port 3001 in use?`                         | Another program has the port 8080, 8081 or 3001 | The first command of step 5 names it. End it and try again                 |
| `is in use by another Control Plane`                                        | The Control Plane is running already            | Go on with that one. The first command of step 5 shows it                  |
| `401` from `ngpu`, or `Invalid or missing API key`                          | This terminal doesn't know your keys            | Run `. .data/rented/env` in it                                             |

After a question, `ngpu fleet` shows what has gone wrong. In a line with `[failed]`, look at what comes right after `ago:`.

| What you see                                                                            | What it means                                                                                                                  | What to do                                                                                                                                                                                                  |
| :-------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `400` for every GPU                                                                     | All of them are sold out                                                                                                       | Try later, or name others: run `ngpu deployments delete first-gpu`, and create it again as in step 6. [RunPod's list](https://docs.runpod.io/references/gpu-types) has the names                            |
| `402`                                                                                   | Your credit is used up                                                                                                         | Pay in more                                                                                                                                                                                                 |
| `401` or `403`                                                                          | RunPod doesn't accept the key, or the key lacks **Read** and **Write** for **Pods**                                            | Create a new key, put it into the file and load that. Add RunPod again as in step 6, but with `--id runpod-2`. Then run `ngpu deployments delete first-gpu`, and create it again with `--provider runpod-2` |
| `the machine has ended`, and further on `The worker has reported:`                      | The machine couldn't load or run the model. RunPod has started its worker again, up to three times, and then ended the machine | Look up what comes after `reported:` under [Why a start has failed](./cloud-deployment.md#why-a-start-has-failed). If it has `AccessDenied` or `NoSuchKey` in it, repeat the check of step 7                |
| `the machine has ended`, and further on `The worker has reported nothing to` an address | The machine couldn't reach your Gateway there for two minutes, or its worker has never run                                     | Compare the address with the one of the tunnel, and repeat the check with `/health` from step 5. If both are right, ask again, and read the Pod's **Logs** in RunPod's list while it starts                 |
| `state=starting` for more than five minutes, without an `error`                         | The machine is slow                                                                                                            | Open the Pod in RunPod's list and read its **Logs**. If you don't want to wait, restart the Gateway: it deletes the machine at once                                                                         |

While RunPod still tries to start the worker, the machine has `state=starting` in `ngpu fleet`, with the reason after `error=`. After a failed start, your next question rents a new machine. The old one can stay in `ngpu fleet` as `state=deleting` for a few minutes, even if RunPod's list has no such Pod any more. Then it costs nothing.

## Where to Go from Here

- **Use it in a coding harness:** the address is `http://127.0.0.1:8080/v1`, the key is `NGPU_KEY` in your file, and the model is `qwen3-4b`. See [Coding Harness Integration](./harnesses.md). Don't use the tunnel's address for this, because this kind of tunnel doesn't pass on streamed answers.
- **Use a larger model:** upload its file as in step 4. Then add the model, a deployment and an API key for it as in step 6, with names of their own. Set `--vram-mb` at least to the size of the file in MB, because nearGPU also takes the size of the rented disk from it: twice as much, and never less than 40 GB. Name only GPUs with enough memory, because nearGPU doesn't check that.
- **Keep the address:** a tunnel like this one is only meant for testing. [Option B of the Cloud Deployment Guide](./cloud-deployment.md#option-b--home-mac-gateway-via-cloudflared-cloudflare-tunnel) has one that stays.
- **Use your own Mac first,** and a rented GPU only when that one is busy: see [Register Providers](./cloud-deployment.md#6-register-providers-local-first-failover-topologies--keys-bun-run-ngpu).
