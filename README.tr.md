<div align="center">

# Konak

**Windows bilgisayarınızı, terminale dokunmadan ailenizin ev sunucusuna dönüştürün.**

![Windows 11](https://img.shields.io/badge/Windows-11-0078D4?style=flat-square)
![Rust + Tauri](https://img.shields.io/badge/Rust-Tauri-B7410E?style=flat-square)
![Uygulama](https://img.shields.io/badge/uygulama-12-2563EB?style=flat-square)
[![GPL-3.0](https://img.shields.io/badge/lisans-GPL--3.0-3DA639?style=flat-square)](LICENSE)
![Durum](https://img.shields.io/badge/durum-erken%20s%C3%BCr%C3%BCm-D9A03A?style=flat-square)
![Vibe coded](https://img.shields.io/badge/vibe-coded-8A63D2?style=flat-square)

[English](README.md) · **Türkçe**

<img src="docs/hero.svg" alt="Ortada Konak'ın çalıştığı bir Windows bilgisayar. Evdeki bir televizyon, bir telefon, bir dizüstü ve bir tablet uygulamalarını adlarıyla açıyor: movies.local, photos.local, cloud.local ve recipes.local." width="760">

</div>

Filmleriniz, telefonunuzdaki fotoğraflar, dosyalarınız, parolalarınız, ailenizin tarifleri ve bütçesi:
Konak bunların uygulamalarını zaten sahip olduğunuz bilgisayarda çalıştırır, evdeki her cihaz da onları
adıyla açar, örneğin `http://filmler.local`. Verileriniz evinizde kalır, abonelik yoktur.

Kendi sunucunuzu kurmak genellikle bir hafta sonu ve bir terminal ister: Linux ortamı, konteynerler, ağ
adları, güvenlik duvarı kuralları, sertifikalar, yedekler. Konak hepsini kendisi yapar. Bir uygulama
seçersiniz, Kur'a tıklarsınız ve kurulumunu tarayıcıda bitirirsiniz.

> [!WARNING]
> **Konak erken bir sürüm.** Özellikler, dosya biçimleri ve kurulum düzeni hâlâ değişebilir. Başka kopyası olmayan verileri
> Konak'ta tutmayın.

> [!NOTE]
> **Bu proje "vibe coded".** Kodu bir yapay zekâ asistanıyla yazıldı. Verilerinizi emanet etmeden önce
> koda göz atın.

<div align="center">

<a href="docs/screenshots/app-detail-light.png"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/app-detail-dark.png">
  <img alt="Bir uygulamanın sayfası: ev ağındaki adresi, bekleyen bir güncelleme, durumu ve kaynakları" src="docs/screenshots/app-detail-light.png" width="900">
</picture></a>

</div>

## Kurulum

Gerekenler:

- x64 bir bilgisayarda Windows 11 (Intel ya da AMD; ARM bilgisayarlar henüz desteklenmiyor), donanım
  yazılımında sanallaştırma açık (çoğu bilgisayarda açıktır).
- Bellek: birkaç küçük uygulama için 8 GB yeter; fotoğraf ve medya uygulamaları birlikte için 16 GB.
- Disk alanı: Konak'ın kendi Linux ortamı için birkaç GB, ardından her uygulamanın imajları (birkaç yüz
  MB ile birkaç GB arası) ve verileri.
- Konak kurulurken ve bir uygulamayı kurarken ya da güncellerken internet bağlantısı.

1. [Son sürümden](https://github.com/ozza/konak/releases/latest) `Konak_<sürüm>_x64-setup.exe` dosyasını indirin.
2. Çalıştırın. Kurulum dosyası henüz kod imzalı değil, bu yüzden Windows "Windows bilgisayarınızı korudu"
   diyebilir. **Ek bilgi**'yi seçin, uygulamanın Konak olduğunu görün, sonra **Yine de çalıştır**'a tıklayın.
   Sürüm sayfasındaki SHA-256 değeri, dosyanın eksiksiz indiğini gösterir.
3. Konak açılır ve gerisini kendisi kurar. Yönetici iznini bir kez ister. Bilgisayarda WSL henüz yoksa
   bir kez yeniden başlatma isteyebilir; ardından kendiliğinden devam eder.

Konak kendi güncellemelerini günde bir kez denetler ve Güncellemeler sayfasında gösterir; isterseniz gece
kendiliğinden kurar. Yalnızca kendi sürüm anahtarıyla imzalanmış güncellemeleri kurar. Güncelleme
sırasında uygulamalarınız Konak'la birlikte yeniden başlar ve birkaç dakika erişilemez.

### Konak nelere bağlanır

Konak kullanım verisi göndermez. Yalnızca şunlar için internete çıkar:

- Günde bir kez, daha yeni bir Konak olup olmadığını görmek için GitHub'a (Ayarlar'dan kapatılabilir);
  bir güncelleme kurduğunuzda da indirmek için.
- Kurulum sırasında: WSL için Microsoft'a, Debian imajına ve paket yansılarına, docker-compose için
  GitHub'a.
- Bir uygulamayı kurarken, güncellerken ya da geri yüklerken: uygulamanın imajları için Docker Hub'a ve
  GitHub'ın konteyner kayıt defterine.

Uygulamaların kendileri de internete çıkabilir, örneğin film görselleri indirmek için.

### Yedekleme ve geri yükleme

Ayarlar › Yedekler'de bir yedek klasörü ve bir parola seçin. Her yedek tek bir şifreli dosyadır: içinde
uygulamalarınızın ayarları ve veritabanları, Konak'ın kendi ayarları ve sertifikası, bir de "Neler yedeklenecek"
altında işaretlediğiniz dosyalar (Fotoğraflar ve Medya klasörleriniz, her uygulamanın dosyaları) vardır.

- **Parola.** Konak parolayı bu bilgisayarda, Windows hesabınıza özel korumayla saklar; zamanlanmış yedekler
  bu sayede kendiliğinden çalışır. Parolayı başka bir yere de not edin: bir yedek, alındığı parola olmadan
  açılamaz ve kaybolan parolayı kimse kurtaramaz. Parolayı değiştirdikten sonra eski yedekler eski parolayı
  ister.
- **Değiştirme.** Kurulu bir uygulamayı geri yüklemeden önce Konak sorar. **… yedektekiyle değiştirilsin**
  işaretliyse uygulama ve şimdiki verileri yedektekiyle değiştirilir; şimdiki veriler geri yükleme başarılı
  olunca silinir ve geri alınamaz. İşaretli değilse geri yükleme başlamaz; diğerlerini geri yüklemek için o uygulamanın işaretini
  kaldırın. Geri yükleme yarıda kalırsa uygulama eski haline döner.
- **Sertifika.** Konak'ın sertifikası yedekten yalnızca henüz hiç uygulama kurulmamış bir bilgisayarda (örneğin
  yeni bir bilgisayarda) geri gelir. Böylece eski bilgisayara güvenen telefonlar ve diğer cihazlar çalışmaya
  devam eder. Uygulama kurulu bir bilgisayarda Konak kendi sertifikasını tutar ve her cihazın ona bir kez
  güvenmesi gerekir.

### Kaldırma

Konak'ı Windows Ayarlar › Uygulamalar › Yüklü uygulamalar'dan kaldırın. Kaldırıcının ilk sayfasındaki
**Uygulama verilerini sil** kutusu Konak'ın verilerine ne olacağını belirler:

- İşaretli değilse (varsayılan): uygulamalar ve Konak içinde tuttukları her şey (ayarlar, parolalar,
  veritabanları) diskte kalır, çoğu zaman birkaç GB; Konak yeniden kurulunca kaldığı yerden devam eder.
  Sonradan silmek için Konak'ı yeniden kurun ve kutuyu işaretleyerek kaldırın.
- İşaretliyse: Konak bir kez daha sorar, sonra kalıcı olarak siler.

Her iki durumda da şunlar kalır: Fotoğraflar ve Medya klasörleriniz ile uygulamalarınızın dosyalarını
tutan klasörler, yedek dosyalarınız ve WSL'nin kendisi. Konak'ın sertifikasını kuran telefonlar ve
başka bilgisayarlar, siz onların sertifika ayarlarından kaldırana dek onu tutar. Kurulumun Özel'e çevirdiği ev ağı Özel kalır.

## Uygulamalar

Bir evin her gün kullanabileceği on iki uygulama:

| | Uygulama | Ne işe yarar |
|---|---|---|
| Film ve müzik | [Jellyfin](https://jellyfin.org) | Filmlerinizi, dizilerinizi ve müziğinizi her cihazda izleyin, dinleyin. |
| Sesli kitap | [Audiobookshelf](https://www.audiobookshelf.org) | Her yerde dinleyin, kaldığınız yerden devam edin. |
| Fotoğraf | [Immich](https://immich.app) | Telefonunuzdaki fotoğraf ve videoları yedekleyin, hepsine tek yerden bakın. |
| Dosya | [Nextcloud](https://nextcloud.com) | Dosyalar, takvimler ve kişiler için kendi bulutunuz. |
| Belge | [Paperless-ngx](https://docs.paperless-ngx.com) | Kâğıtlarınızı tarayın, her faturayı ya da sözleşmeyi metnini arayarak bulun. |
| Parola | [Vaultwarden](https://github.com/dani-garcia/vaultwarden) | Bitwarden uygulamaları ve tarayıcı eklentileriyle çalışan bir parola yöneticisi. |
| Not | [Memos](https://usememos.com) | Hızlı notlar, listeler ve bağlantılar, sade bir zaman akışında. |
| Yer imi | [Linkding](https://linkding.link) | Saklamak istediğiniz web sayfalarını kaydedin, yeniden bulun. |
| Tarif | [Mealie](https://mealie.io) | Tarifler, haftanın yemek planı ve alışveriş listeleri. |
| Yapılacaklar | [Vikunja](https://vikunja.io) | Ortak yapılacaklar listeleri, ev işleri ve panolar. |
| Bütçe | [Actual Budget](https://actualbudget.org) | Ev bütçesini planlayın, her harcamayı takip edin. |
| İzleme | [Uptime Kuma](https://uptime.kuma.pet) | Uygulamalarınızdan ya da sitelerinizden biri durunca haber verir. |

Her uygulama kataloğa girmeden önce temiz bir Windows bilgisayarda denendi: kurulum, yedekleme, geri
yükleme, güncelleme ve geri alma. Katalog büyümeye devam ediyor. Kullandığınız bir uygulama eksik mi?
[Önerin](../../issues).

Güvenli bağlantı isteyen Vaultwarden ile Actual Budget'ın Android uygulamaları henüz denenmedi.

## Özellikler

- **Tek tıkla kurulum.** Tek bir yönetici izniyle WSL 2, Konak'ın kendi gizli Linux ortamı, güvenlik
  duvarı kuralları ve yerel bir sertifika yetkilisi kurulur. Docker Desktop gerekmez.
- **Port yerine ad.** Her uygulama değiştirebileceğiniz bir `.local` adı alır. `.local` adlarını
  açamayan bir telefon çoğu uygulamaya bilgisayarın IP adresiyle ulaşır.
- **Yol gösteren kurulum.** Kısa bir sihirbaz uygulamanın ne yaptığını, ne kadar bellek istediğini ve
  dosyalarının nerede duracağını anlatır, başlamadan önce bilgisayarı kontrol eder.
- **Geri alınabilen güncellemeler.** Konak güncellemeden önce uygulamanın anlık görüntüsünü alır, bir
  şey ters giderse ona döner ve güncellemeyi 7 gün içinde geri almanıza izin verir.
- **Şifreli yedekler.** Uygulamalar, verileri ve Fotoğraflar ile Medya klasörleriniz zamanlanmış
  olarak tek bir şifreli dosyaya yedeklenir. Hepsini ya da yalnızca bazı uygulamaları, aynı bilgisayara
  ya da yeni bir bilgisayara geri yükleyin.
- **Yalnızca ev ağı.** Uygulamalara evden ulaşılır, ortak ağlarda erişim kapalıdır. Windows hiçbir
  zaman "erişime izin ver" diye sormaz.
- **Gereken yerde HTTPS.** Güvenli bağlantı isteyen uygulamalar sertifikalarını, yalnızca `.local`
  adlarını imzalayabilen Konak'ın kendi yetkilisinden alır.
- **Sorunları anlatır.** Ağ, güvenlik duvarı, 80 numaralı port ve WSL için yerleşik kontroller, her
  birinde çözüm sade bir dille.
- **Yapay zekâ asistanlarıyla çalışır.** Yerel bir MCP sunucusu, bir yapay zekâ ajanının durumu ve
  günlükleri okumasına, sorun gidermesine ve yedek almasına izin verir. İstediği her değişiklik sizin
  tıklamanızı bekler.
- **Türkçe ve İngilizce,** açık ve koyu tema.

## Ekran görüntüleri

Uygulama ekleme: katalog, her uygulamanın bellek ihtiyacı ve kurulum paneli.

<a href="docs/screenshots/add-app-dark.png"><img alt="Kategorileri, her uygulamanın bellek ihtiyacı ve kurulum paneliyle uygulama kataloğu" src="docs/screenshots/add-app-dark.png" width="900"></a>

Yedekler: günlük zamanlama, yedeğe girenler ve şimdiye kadarki yedekler.

<a href="docs/screenshots/backup-dark.png"><img alt="Yedek ayarları: günlük zamanlama, neyin yedekleneceği ve yedeklerin listesi" src="docs/screenshots/backup-dark.png" width="900"></a>

## Nasıl çalışır

```
Konak (Tauri uygulaması + bildirim alanı)
├── Caddy             LAN IP'nizde ters vekil: <ad>.local → uygulama
├── mDNS yanıtlayıcı  konak.local'ı ve her uygulamanın adını duyurur
└── WSL 2 dağıtımı "konak"
    └── Podman + docker-compose
        └── her uygulama için bir compose projesi, yalnızca 127.0.0.1'de
```

Konak, Rust çekirdeği ve Svelte arayüzü olan bir [Tauri](https://tauri.app) uygulamasıdır. Caddy ve
mDNS yanıtlayıcı Windows programı olarak çalışır. Her uygulama, imajları özetle (digest) sabitlenmiş
sade bir compose projesidir; diğer cihazlar ona yalnızca Caddy üzerinden ulaşır. Katalogdaki bir
uygulama tek bir klasördür: tanımı, compose dosyası ve iki dildeki metinleri.

## Platformlar

| Platform | Durum |
|---|---|
| Windows 11 (x64) | Erken sürüm |
| Linux | Planlanıyor |
| macOS | Planlanıyor |

## Yol haritası

- Katalogda daha fazla uygulama
- Ev dışından erişim için yol gösteren bir Tailscale kurulumu
- `.local` adları yerine kendi alan adınız (örneğin `home.arpa`)
- Linux ve macOS sürümleri

## Katkı

Sorun bildirimleri, uygulama önerileri ve fikirler memnuniyetle karşılanır. Büyük bir değişikliğe
başlamadan önce lütfen bir issue açın. Uygulama eklemek için
[`app/README.md`](app/README.md#adding-an-app) içindeki kontrol listesini izleyin: bir pull request o
uygulamanın klasörüne ve kilit dosyasının bir satırına dokunur.

<details>
<summary><b>Kaynaktan derleme</b></summary>

Windows 11 x64, [Node.js](https://nodejs.org), [Rust](https://rustup.rs) ve "Desktop development with
C++" seçili Visual Studio Build Tools gerekir.

```powershell
cd app
npm install
powershell -File scripts/prepare-bins.ps1   # Caddy'yi indirir, mDNS yanıtlayıcıyı derler
npm run tauri build                          # kullanıcıya özel kurulum: src-tauri/target/release/bundle/nsis/
```

Geliştirme çalıştırmaları, Konak'ın dosyalarını nerede tuttuğu, MCP sunucusu, uygulama ekleme,
kaldırma ve sürüm çıkarma [`app/README.md`](app/README.md) içinde anlatılıyor (İngilizce).

</details>

## Lisans

Konak, [GNU Genel Kamu Lisansı](LICENSE) sürüm 3 ya da sonrası altında özgür bir yazılımdır. Kurduğu
uygulamalar ve Caddy gibi birlikte gelen araçlar kendi lisanslarını korur.
