# Ferry 設計概觀

[English](overview.md)

狀態：**草稿，討論中。** 每一節都標明它是已決定、提議，還是仍待解。提議只是起點，不是決定。

## 目標

Ferry 要取代 rsync。它首先必須勝過 rsync 的是速度。

## 設計文件

- [架構](architecture.zh-TW.md)：client、server、peer，以及它們如何連接。
- [管線](pipeline.zh-TW.md)：資料在一次傳輸中如何流動。
- [與 rsync 的一致性測試](rsync-parity.zh-TW.md)：測試怎麼檢查 Ferry 留下的結果與 rsync 相同。
- [傳輸協定](protocol.zh-TW.md)：一次傳輸的每一條連線，怎麼建立，上面傳什麼，到每個位元組。
- [儀表板](dashboard.zh-TW.md)：傳輸進行時 client 顯示什麼。
- [效能剖析](profiling.zh-TW.md)：一次傳輸的 thread 把時間花在哪裡，以及卡住時每條 thread 停在哪裡。
- [未來的改進](future.zh-TW.md)：Ferry 以後可能做得更好的地方，都還沒排定。

還在研擬中的設計改動是草稿，放在 `docs/drafts/`，決定之後再寫進這裡。

## 術語

| 術語 | 意義 |
|---|---|
| client | 你執行的 `ferry` 指令。它負責準備、啟動一次傳輸的兩個 server、建立兩者之間的 stream，並顯示它們回報的內容。它的生命週期與指令相同 |
| server | client 透過 transport 在某個 host 或本機上啟動的 `ferry server` 行程。它執行一個 peer，並在其 control connection 關閉時結束 |
| peer | 傳輸的一方，一律在 server 中執行 |
| Source, Destination | 讀取檔案的 peer，以及寫入檔案的 peer |
| pipe | 連線 ready 之後攜帶的東西，一種內容一條，單向、依序、可靠：程式像寫檔一樣寫它，窗口用完就等，另一端讀到什麼就是什麼。stream 有 control、manifest、data 與 answers；control connection 有 control 與 reports。怎麼送、壓不壓縮，是 transport 的事 |
| 記錄 | manifest、data 或 answers 上的一件事：先是長度，再是它的編碼。data 上是整個檔案、一段、分段檔案的雜湊、打不開的檔案，或 data 的結束 |
| segment | 大於 2 MiB 的檔案的 2 MiB，從 2 MiB 的倍數開始，帶著它在整個檔案的雜湊中那一部分的 chaining value；由各段合併出的雜湊，在最後一段之後自成一筆記錄。2 MiB 以內的檔案整個放在一筆記錄裡 |
| 塊 | data pipe 的最多 2 MiB，由 transport 不管記錄的邊界切出，連線壓縮時以 zstd 單獨壓縮，帶著編號，所以可以走任一條 stream |
| packet | 訊息的 pipe 上的一則訊息，即 control 或 reports 上的，以及連線 ready 之前的交握：`[type][length][payload]` |

## 已決定

**原則的先後。** 兩條原則衝突時，排在前面的優先：

1. **可靠：** 每個檔案都完整、正確；打錯的路徑，例如重疊的根目錄、`sync` 到 `/` 或家目錄，不會造成損害。結尾的斜線不算打錯：它的意思與 rsync 的相同，會改變行為。
2. **結果與 rsync 相同：** 同樣的輸入，包括結尾的斜線，留下同樣的結果與結束狀態。
3. **速度：** 傳輸開始之後的速度。

下面各節分別詳述。

### 先求可靠再求速度

Ferry 先求可靠，再求快速。兩者衝突時，可靠優先。

**一次傳輸所需的一切，都在開始前備妥。** 在 Ferry 掃描、比較或碰觸任何檔案之前，每條 connection 都已開啟並登入，每個 host 上的 server 都已在執行。任何需要你介入的事，例如密碼、OTP，或首次安裝前的詢問，都在一開始就問完，因此已經開始的傳輸絕不會停下來等你，也絕不會因為缺少一條原本可以先開好的 connection 而半途失敗。準備需要多久就花多久：其中沒有任何部分為了省時間而與傳輸重疊。

**速度指的是傳輸開始後的速度。** 從那時起，當速度與其他目標衝突時，速度優先，除非下文某節另有說明。rsync 慢有兩個結構性的原因，Ferry 兩者都會處理：

1. **它只用一個執行緒。** Ferry 讓傳輸的每個 stage 都平行執行。
2. **它一次處理一個檔案。** Ferry 把許多小檔案一起送出，再在接收端拆開。

### rsync 也做的事，結果與 rsync 相同

使用者從 rsync 而來。同樣的 SOURCE、DESTINATION 與選項，Ferry 在 DESTINATION 留下的結果，以及結束狀態，與 `rsync -a SOURCE DESTINATION`（SOURCE 與 DESTINATION 照寫的原樣，包括結尾的斜線；`sync` 則是加上 `--delete`）相同。過程中說些什麼是 Ferry 自己的事：訊息、警告、進度、儀表板與詢問的方式都不在此限。

- **不同之處是決定的，不是碰巧的。** 每一項都列在下表，附上原因，並由測試檢查。
- **rsync 怎麼做，以實際執行為準，** 不憑記憶。
- **可靠優先：** 拒絕重疊的根目錄、`sync` 到家目錄前先詢問，都是為此而不同。除此之外，這條原則優先於速度：能更快、卻會留下不同結果的做法，要照上面的方式決定。

`tests/rsync.rs` 在每次 push 時，在同樣的目錄樹上執行兩者，比較它們留下的結果與結束狀態；見[與 rsync 的一致性測試](rsync-parity.zh-TW.md)。刻意不同之處：

| 情況 | rsync | Ferry | 原因 |
|---|---|---|---|
| root 無法設定的擁有者，例如被 squash 的地方 | 不設定權限與 mtime，檔案停在 `0700`；結束狀態 23 | 拿掉 setuid 與 setgid，其餘照設，並發出警告；結束狀態 0 | 否則檔案在這裡會以 root 的身分執行；其餘照設，就不會每次都重傳 |
| DESTINATION 在 SOURCE 裡面，或反過來 | 把 SOURCE 複製進自己，或刪掉它 | 拒絕 | 打錯的路徑 |
| `sync` 遇到讀不到的目錄之後 | 不再刪除任何東西 | 只保留與讀不到的項目同名的東西，其餘照刪 | 讀取錯誤不是保留其他一切的理由 |
| `sync` 到 `/` 或家目錄 | 照做 | 先詢問；沒有終端機就拒絕 | 打錯的路徑 |
| 任何路徑都比對不到的規則，如 `./build` 或 `a//b` | 收下，什麼都比對不到 | 拒絕，結束狀態 2 | 打錯的規則：它本來要保護、不讓 `sync` 刪的東西會被刪掉 |
| `copy` 加上 `--delete-excluded` | 會刪，因為 `--delete-excluded` 隱含 `--delete` | 拒絕，提示改用 `sync` | `copy` 不刪東西 |
| `sync` 的 SOURCE 是檔案，或沒有結尾斜線的符號連結 | 把它複製進 DESTINATION，什麼都不刪 | 拒絕，提示改用 `copy`，或加上斜線 | `sync` 讓一個目錄與另一個相同；見下面的「以 rsync 表示法讀取的兩個指令」 |
| 還沒開始就被拒絕的傳輸，例如目錄複製到檔案上 | 結束狀態 3 | 結束狀態 1 | Ferry 的 3 是 `ferry update --check` 發現新版 |
| SOURCE 是 `host:~`，不帶結尾斜線 | 家目錄裡一個名叫 `~` 的項目，因為 rsync 在那裡的 shell 讀到之前，先把單獨的 `~` 轉義了；作為 DESTINATION 時則是家目錄 | 家目錄本身，以它的名字複製進去，與它的路徑相同；作為 DESTINATION 時是家目錄 | 對 shell、對作為 DESTINATION 的 rsync、在 `host:~/…` 裡，`~` 都是家目錄；結尾的斜線再照任何路徑的規則說它的意思 |
| SOURCE 無法讀取，例如不存在，而 DESTINATION 寫成帶結尾的斜線 | DESTINATION 不存在就建立它，結束狀態 23；那裡是檔案則拒絕，結束狀態 3 | 在做任何事之前就說讀不到 SOURCE，結束狀態 23 | 無法開始的傳輸什麼都不做，而且 SOURCE 最先檢查，在連上任何 host 之前 |

### 每個檔案都完整且正確

接收端最終路徑上的檔案，要嘛是舊版本，要嘛是完整且經過驗證的新版本，不論 Ferry 怎麼結束：完成、失敗、被中斷或被終止。這一點與速度衝突時，完整性優先。斷電或系統當機，仍可能讓 Ferry 在那之前剛寫的東西遺失；見第三條。

1. **以檔案為單位的原子性。** Ferry 把每個檔案寫在看不到的地方，等檔案完整後才給它最終名稱。在 Linux 上，檔案系統支援時，檔案寫入期間沒有名稱（`O_TMPFILE`），完成後以 `linkat` 取得自己的名稱；那個名稱已有東西時，先取得暫存名稱，再重新命名蓋過去。其他情況，例如 macOS 或 NFS，每個檔案寫到同一目錄下的暫存名稱，例如 `.foo.ferry-XXXX`，再重新命名。沒有就地寫入的模式。
   執行中斷或失敗時（例如 Source 失敗或 connection 中斷），Destination 都會刪除它未完成之檔案的暫存檔。沒有名稱的檔案，不論行程怎麼結束，都會跟著消失；只有 Destination 本身當機或被終止，才可能留下暫存名稱：在以暫存名稱寫入的地方，或者在 Linux 上，檔案取得暫存名稱、到重新命名蓋過既有名稱之間的那一刻，那時它的內容已經完整。沒有任何系統呼叫能讓沒有名稱的檔案直接取得已被占用的名稱，所以這一刻省不掉，而它也只有緊接著的兩個呼叫那麼長。`sync` 會刪掉留下的，如同 Source 沒有的任何東西；`copy` 不會，因為它不刪任何東西，也分不出那是不是另一個正在那裡執行的 Ferry 的。
2. **端到端驗證。** 傳送端在讀取每個檔案時以 BLAKE3 計算雜湊，接收端則在寫入時計算雜湊。只有兩個雜湊相符，檔案才會取得它的名稱。檔案最多讀到開啟時的大小，與 rsync 相同；讀取期間變小或讀取失敗的檔案會回報為錯誤，且不會重送。讀取期間有變動的檔案，保留它開啟時的 mtime，因此下一次執行會發現它變了，除非那時它的 mtime 在 `--modify-window` 之內仍算相同：就地改寫、大小不變，而且在預設下與那個 mtime 落在同一秒內的改寫不會被發現，副本保留讀到的內容，新舊混雜，與 rsync 相同。`--modify-window -1` 會比較到奈秒。
3. **不 sync。** Ferry 不對寫入的東西 `fsync`，與 rsync 沒給 `--fsync` 時相同：系統自己決定何時寫到儲存媒體，Linux 預設約在半分鐘內。因此傳輸後不久斷電或系統當機，可能遺失它寫的東西：檔案可能有名稱卻是空的，或只有部分內容，被它取代的舊版本也已不在；名稱也可能消失。Ferry 自己結束，不論怎麼結束，都不在此列：它寫的東西在系統的快取裡，照樣會寫到儲存媒體。暫存名稱的檔案在取得名稱前關閉，關閉失敗就讓它失敗，與 rsync 的檢查相同：NFS 上關檔時會把還沒送出的資料送到 server，並等它存好，所以那裡的錯誤，例如 server 的磁碟滿了，會讓檔案失敗。之後寫回時才遇到的錯誤，例如這台機器的磁碟故障，不會被看到，檔案照樣算複製成功：這種錯誤要 `fsync` 才會回報。`--fsync` 可以給，但還沒實作：給了就拒絕。Ferry 到 0.16 為止怎麼 sync 每個檔案、代價多少、為什麼拿掉，以及加回來的做法，見[未來的改進](future.zh-TW.md#把寫入的東西-sync-到磁碟fsync)。

Ferry 不讓整個目的地目錄樹具備原子性。中斷的執行可能留下新舊檔案混雜，但每個檔案都是完整的。再執行一次 Ferry，就能讓目的地達到正確的狀態。

### 第一版至少涵蓋 `rsync -a`

`rsync -a` 代表 `-rlptgoD`，Ferry 第一版全部保留：

| rsync | 保留的內容 |
|---|---|
| `-r` | 目錄，遞迴處理，包含空目錄 |
| `-l` | 符號連結，複製為連結而不跟隨 |
| `-p` | 權限位元，包含 setuid、setgid 與 sticky |
| `-t` | mtime，在兩邊檔案系統都允許時精確到奈秒 |
| `-g` | 群組 |
| `-o` | 擁有者 |
| `-D` | 裝置檔、FIFO 與 socket |

中繼資料在檔案取得名稱之前套用，讓新內容與其中繼資料同時出現。擁有者與群組在模式之前設定，因為 `chown` 會清除 setuid 與 setgid。目錄的 mtime 在其中所有內容寫完之後才設定，由最深的目錄開始，因為寫入目錄會改變它的 mtime。

接收端在寫入時，絕不跟隨目的地中已存在的符號連結。每個路徑都以 `openat` 與 `O_NOFOLLOW` 逐一解析各個組成部分，因此目的地中的連結無法把寫入導向目的地之外。擁有者、權限與 mtime 也以同樣的方式設定，絕不經過連結：比較之後被換成符號連結的項目會失敗，而不會讓目的地之外的檔案被改動。硬連結則是另一回事：被換成指向外部檔案的硬連結時，設定的會是那個檔案的屬性，因為硬連結就是那個檔案。在 Linux 上，若 `fs.protected_hardlinks` 開啟（大多數發行版預設如此），無法對不屬於自己的檔案建立硬連結；macOS 沒有這種保護。

若 Ferry 缺少設定某個項目的權限，它會略過該項並發出警告，而 rsync 則默不作聲。例如：非 root 使用者無法把擁有者設為其他使用者、無法設定自己不屬於的群組、無法設定別人擁有的項目的群組、權限或 mtime，也無法建立裝置檔；root 在被 squash 的地方（例如 NFS）無法設定擁有者；FAT 不保存權限。檔案本身仍會傳輸。

### 以 rsync 表示法讀取的兩個指令 `copy` 與 `sync`

Ferry 有自己的 CLI，而非與 rsync 相容的 CLI，就像 ripgrep 之於 grep。取代 rsync `--delete` 的，是指令的選擇：

| 指令 | 讓 DESTINATION | 等同 rsync |
|---|---|---|
| `ferry copy SOURCE DESTINATION` | 包含 SOURCE 中的一切，並保留它原有的其他內容 | `rsync -a SOURCE DESTINATION` |
| `ferry sync SOURCE DESTINATION` | 與 SOURCE 相同，刪除它原有的其他內容 | `rsync -a --delete SOURCE DESTINATION` |

SOURCE 與 DESTINATION 照 rsync 的方式讀取，包括結尾的斜線，2026-11-02 決定：

- **SOURCE 沒有斜線，複製的是它本身：** 從 `data` 到 `backup`，`data/x` 會成為 `backup/data/x`，`sync` 只刪 `backup/data` 裡的東西。符號連結以符號連結本身複製。
- **SOURCE 有斜線，複製的是它的內容：** 從 `data/`，`data/x` 會成為 `backup/x`，`sync` 讓 `backup` 本身與 `data` 相同。
- **DESTINATION 有斜線，表示它是目錄：** 複製到 `new/` 的檔案會放進去，不存在就建立。

在那之前，Ferry 把每個 SOURCE 都當成它的內容，兩邊的斜線都沒有意義，因此不小心多打或少打的斜線，例如 tab 補全補上的，不會改變任何事。但使用者從 rsync 而來，熟悉它的表示法：照 rsync 的習慣寫 `ferry sync data /mnt/backup`，本意是把 `data` 放進 `/mnt/backup`，結果卻讓 `/mnt/backup` 與 `data` 相同，刪掉其中其他的一切。現在 tab 補全補上的斜線，作用與在 rsync 中相同。`sync` 先詢問的 `/` 與家目錄，看的是它會刪除的地方：`ferry sync data ~` 只刪 `~/data` 裡的東西，不會詢問。

每個指令只接受一個 SOURCE。

### 持續監看：`--watch SECONDS`，一輪接一輪

2026-11-03 決定，取代原本列為非目標的這一項：`copy` 與 `sync` 加上 `--watch SECONDS`，持續看著 SOURCE，它一改變就再傳一次，仍然是單向，直到被停止，或某一輪失敗；見[持續監看](../cli.zh-TW.md#持續監看)。

- **一輪就是一次傳輸。** 每一輪都完整列出 SOURCE，與 DESTINATION 比較，和沒有 `--watch` 時一樣，所以一輪和一次傳輸一樣正確；漏掉的改變，會由之後任何改變觸發的那一輪帶過去。只準備一次的東西都沿用，包括每台 host 的 SSH connection；每一輪的 server 是新的。
- **事件優先，沒有事件才重掃。** SOURCE 所在的地方有一個 watcher，由系統告知每個改變；下一輪在第一個有改變的時間點開始，時間點從上一輪結束算起，每 SECONDS 秒一個，0 表示立即。看不到所有改變的地方，例如不會告知其他機器所做改變的網路檔案系統，每個時間點都傳一輪。
- **仍然只有一條 SSH connection，斷了 watch 就失敗**，和單次傳輸一樣：不會重新登入。

權衡過的做法中，為什麼這樣選：

- **事件優先，沒有事件的地方才重掃**，因為 Ferry 兩種用法都有：在本機改、複製到叢集上，改變要馬上過去；以及把叢集上的機器寫出的東西拉回來，它們在網路檔案系統上，別處做的改變沒有事件告知。只靠重掃兩者都能用，但比較慢，而且不管有沒有改變，每一輪都是這種檔案系統的 metadata server 的負擔。
- **每次改變都完整傳一輪，而不是只比對改了的部分：** 這樣一輪就是一次傳輸，和一次傳輸一樣正確；漏掉的事件，例如 inotify 不回報的、經過 `mmap` 的改變，會由之後任何改變觸發的那一輪帶過去。只比對改了的部分列在[未來的改進](future.zh-TW.md#watch-只比對改了的部分)。所以信任事件的地方，不會照時間點完整傳一輪：Apple 的 FSEvents 指南與 Syncthing 都建議偶爾來一次，以防漏掉的事件沒有後來的事件補上。
- **兩輪之間留著的是只準備一次的東西**，不是 server：每一輪重新登入，每次都要一個 session，在 nano4 上是 10 到 16 秒，還要 OTP；server 跨輪留著，則需要重新開始一輪的訊息，以及把它們的狀態歸零。watcher 是第三種角色的 server，由 host 的 monitor 像啟動其他 server 一樣啟動，所以一輪仍然就是一次傳輸。
- **SECONDS 決定一輪最早什麼時候來**，中間的事件累積起來，沒有預設值：`--watch 0` 是立即。

別人怎麼做：

| 工具 | 怎麼得知改變 | 之後 |
|---|---|---|
| lsyncd | inotify 或 fsevents | 事件累積 `delay` 秒，或 1000 個，才呼叫 rsync；啟動時完整 rsync 一次 |
| Mutagen | macOS：在根目錄設一個遞迴的 watch；Linux：輪詢，預設每 10 秒，加上對最近改過的內容設少量 inotify watch；native watching 失敗時退回輪詢 | 文件沒寫 |
| Syncthing | 檔案系統的 watcher，加上每小時一次完整掃描 | 改變累積 10 秒才掃描，刪除再多 1 分鐘；watcher 開著也保留完整掃描，因為 watcher 可能漏掉改變 |

出自 [lsyncd](https://lsyncd.github.io/lsyncd/manual/config/layer4/)、[Mutagen](https://mutagen.io/documentation/synchronization/watching/) 與 [Syncthing](https://docs.syncthing.net/users/syncing.html) 的文件，2026-11-03 查的。依 [inotify(7)](https://man7.org/linux/man-pages/man7/inotify.7.html)，inotify 看不到其他機器在網路檔案系統上做的改變，每個目錄要一個 watch，佇列滿出來、事件遺失時會說；依 Apple 2012 年的指南，FSEvents 一個就看整棵樹，並會說哪個目錄要重掃。這兩種情況都會觸發一輪。

2026-11-03 量的，release build，每秒在 SOURCE 寫一個新檔，從寫入到複製它的那一輪結束，script 在 `.scratch/watch-measure/measure.py`，樹是 1 byte 的檔，每個目錄 10 個：

| 檔案數 | 本機到本機，ext4，cache 是熱的 | 本機到 fatcat，它非常忙 |
|---|---|---|
| 1 | 0.12 s | 1.4 s，最多 5.3 |
| 10,000 | 0.20 s | 2.9 s，最多 9.8 |
| 100,000 | 0.31 s | 2.8 s，最多 7.9 |

其中 0.05 s 是 watcher 把改變攢在一起的時間。fatcat 當時負載約 45／56 核，同一時段單次 `sync` 一個檔到那裡要 0.8 到 4.4 s：這些數字說的是它有多忙，不是一輪的成本。本機上，watch 開始 0.19 s 後，watcher 已經看著 10,000 個目錄、100,000 個檔。nano4 沒量，因為那裡的新連線要 OTP。

### 在 Linux 上以 `getent` 查詢名稱

Linux 的 release 是靜態 musl build，看不到 LDAP 或 SSSD 帳號，因此擁有者與群組透過系統的 `getent` 依名稱對應；見 [Linux 上的靜態 musl build](architecture.zh-TW.md#以-getent-查詢名稱)。

## 提議

### 常見 rsync 用法的對應寫法

常見的 rsync 用法需要有文件記載的對應寫法。若日後發現直接替換的相容性很重要，可以再加上相容層。

### `-a` 中繼資料的行為

- **`-a` 是預設。** Ferry 不需任何旗標就保留上述所有項目。
- **擁有者與群組依名稱對應，與 rsync 相同。** manifest 攜帶數字 ID；在第一個使用某個 ID 的項目之前，Source 會送出它的名稱，僅送一次。Destination 把每個名稱對應到自己的 ID；未知的名稱保留其數字。`--numeric-ids` 不送任何名稱。ID 0 絕不對應。
- **無法設定的不算差異。** 這個行程無法設定的擁有者，以及別人擁有的項目的權限或 mtime。否則每個這樣的項目，每次執行都會看起來有變動。
- **權限警告會彙總。** 沒有 root 時，每個檔案都可能無法保留其擁有者，若每個檔案一則警告，會淹沒其他一切。Ferry 每種情況回報一則警告，附上數量與幾個路徑範例：無法設定的擁有者、權限或 mtime，因無法設定執行時的擁有者而拿掉的 setuid 或 setgid，以及無法建立的 socket 與裝置檔。以 `--verbose` 列出每個路徑仍有待實作。
- **裝置編號照原樣複製。** Linux 與 macOS 對主、次裝置編號的編碼方式不同，因此在兩者之間複製的裝置檔不太可能有意義。

### `ferry sync` 的行為

**已依所述實作。**

- **刪除在傳輸期間執行，一次一個目錄**，與 rsync 的預設相同。Source 列得出、但讀不到的名字仍在 manifest 中，標記為無法讀取，Destination 對同名的項目保持原樣：來源端的讀取錯誤絕不會讓檔案看起來是多餘的。rsync 則在 I/O 錯誤後完全停止刪除，因為它不知道遺失的是哪個名字。中途停止的傳輸可能讓 Destination 比原本少；再執行一次就會補齊。
- **多餘的檔案在傳輸期間逐一目錄找出。** 當 Destination 從 manifest 取得某個目錄的完整清單時，它讀取自己那份目錄，並記下 Source 沒有的項目。並在那時、在建立該目錄的任何東西之前刪除它們，什麼都不保留。
- **`ferry sync --dry-run` 會列出將被刪除的項目**，以及將傳輸的項目，依 manifest 順序。實際執行時會留下或失敗的，dry run 同樣警告或失敗，並以同樣的狀態結束，與 rsync 相同，只要不改動任何東西就能知道。
- **SOURCE 與 DESTINATION 不可重疊。** 每個 server 告訴 client 它的根目錄在 kernel 眼中是什麼：它的 device 與 inode，以及它上面每一層目錄的 device 與 inode。DESTINATION 若就是 SOURCE、在 SOURCE 裡面，或包含 SOURCE，`copy` 與 `sync` 都會在任何改動之前拒絕，dry run 也一樣：把一個目錄 sync 進包含它的目錄，會刪掉它。傳輸期間也做同樣的檢查，所以若有 mount 讓一個根目錄出現在另一個裡面，傳輸會停止：Source 的掃描絕不進入 Destination 的根目錄（還不存在時，是將要裝著它的目錄），Destination 也絕不進入 Source 的根目錄，更不刪除它或它上面的任何目錄。只有兩個 server 在同一個 kernel 上執行時，才比較 device 與 inode。
- **以 NFS 共用一台 NAS 的兩台 host，在 Linux 上也做同樣的檢查。** 兩邊在不同地方時，每個 server 還會說 NFS 以什麼認得它的根目錄與上面每一層目錄：inode 與 file handle。handle 由 `name_to_handle_at` 取得，不需要特別的權限；同一個 export 的每個 client 拿到的都相同，不會與別的檔案相同，同名的目錄重建之後也會不同。只比 inode 不行，因為每個 Btrfs subvolume 的根 inode 都一樣；檔案系統的 ID 在 NFS 上是 0，也不行。client 會把一個名稱原本是什麼保留一陣子，所以要從最上層開始，每一層都先重新詢問，再到裡面查下一層，否則會漏掉其他 host 剛做的改變。傳輸期間，只有 inode 與要找的相同的目錄才取 handle。兩邊的根目錄都在 NFS 上、卻拿不到 handle 時，`sync` 警告一次，然後照常進行，因為這樣的兩個根目錄多半沒有重疊。檢查不到的有：其他網路檔案系統，它們的 handle 只在自己的 kernel 有意義，或根本沒有；macOS，沒有這個呼叫；host 就是 NAS 本身，檔案在那裡不在 NFS 上；以及同一個目錄經由兩個 export，因為 handle 裡有 export 的 ID。這個 ID 可以手動設定（`fsid=`），兩台 NAS 設成相同時，兩個 export 的目錄本身可能有相同的 handle，雖然沒有重疊也會被拒絕。
- **sync 可能誤清空的 DESTINATION 會先詢問。** `sync` 進 `/`、某個家目錄，或包含家目錄的目錄（例如單獨的 `host:`）時，會先詢問；沒有終端機時拒絕，除非給了 `--allow-dangerous-destination`。`--yes` 不算同意。dry run 只警告。`copy` 不刪除任何東西，所以不會詢問。
- 刪除遵循與寫入相同的符號連結規則：絕不跟隨連結離開目的地。
- **除非加 `-x`，刪除會進入 mount point，與 rsync 相同。** 一個多餘的目錄若是 mount point，或其中有 mount point，會連同另一個檔案系統上的內容一起刪除。加 `-x` 時，不刪除 Destination 根目錄以外的檔案系統上的任何東西，也不刪除這種目錄本身；包含這種目錄的目錄會連同它一起保留，其中其他的東西照常刪除，並發出警告。加 `-x` 時掃描也停在 mount point：送出 mount point 本身，但不送其中的內容，與 rsync 的 `-x` 相同。

### 日後支援並已在設計中預留空間

- 硬連結（rsync `-H`）
- 稀疏檔案（rsync `-S`）
- xattr（rsync `-X`）
- `--verify`：從磁碟重新讀取每個寫入的檔案，以抓出磁碟或檔案系統的錯誤，代價是所有內容都要讀兩次
- `--fsync`：sync 寫入的東西，讓傳輸後不久斷電也不會遺失；這個選項現在可以給，但實作之前會被拒絕；見[未來的改進](future.zh-TW.md#把寫入的東西-sync-到磁碟fsync)

### 不在計畫中

ACL（rsync `-A`）、atime（`-U`）、建立時間（`-N`）與檔案旗標。POSIX ACL 與 macOS 或 NFSv4 ACL 無法互相對應。

### 範圍僅限單向

Ferry 讓目的地與來源一致。以下不是目標：

- 雙向同步（unison 與 Syncthing 的領域）；`--watch` 只是單向，讓 DESTINATION 隨著 SOURCE 的改變與它一致
- 整個目的地目錄樹的原子切換
- 續傳部分傳輸的檔案：中斷的檔案會從頭重送。若有需要，可能再重新考慮。
- 差異傳輸：變動的檔案整個送出，如同 rsync 的 `--whole-file`。

## 待解問題

1. **典型的工作負載。** 多少檔案、什麼樣的大小分布，透過什麼網路：區域網路、跨資料中心，還是在叢集之間，例如 NCHC？
2. **rsync 在實務上的痛點。** 是大量檔案耗時很久，還是大檔案吃不滿頻寬？
