//! The catalog of the texts a person reads: one
//! [`Text`] per message, one file per language. Every catalog is an exhaustive
//! `match`, so a language that lacks a text does not compile. Adding a language:
//! a [`Lang`] variant and a file here.
//!
//! Every Rust text is here; Slint uses `@tr` and the extension has its own
//! `t()` table. A text kept after it is made is an
//! [`i18n::Msg`] (every language captured), never a `String` rendered once.

use std::fmt;

use crate::i18n::{self, Lang};

mod en;
mod vi;

/// A message of the catalog, with its arguments already written out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Text {
    /// `"The log was deleted. A worker that is running starts its own log anew at the next start."`
    LogDeleted,
    /// `"The log could not be deleted: {error}"`
    LogDeleteFailed { error: String },
    /// `"The log setting could not be saved: {error}"`
    LogSwitchFailed { error: String },
    /// `"Preparing download…"`
    PreparingDownload,
    /// `"This file cannot be used: {error}"`
    FileCannotUsed { error: String },
    /// `"Automatic"`
    Automatic,
    /// `"Ollama (local)"`
    OllamaLocal,
    /// `"LM Studio (local)"`
    LmStudioLocal,
    /// `"Custom"`
    Custom,
    /// `"Default. Finds small text and sound effects too."`
    DefaultFindsSmallTextSoundEffects,
    /// `"The one of earlier versions. CPU only."`
    OneEarlierVersionsCpuOnly,
    /// `"The default of earlier versions. CPU only."`
    DefaultEarlierVersionsCpuOnly,
    /// `"Fast and light, suits the CPU. Weights for non-commercial use only."`
    FastLightSuitsCpuWeightsNon,
    /// `"Default. Most accurate, can use a GPU. Weights for non-commercial use only."`
    DefaultMostAccurateWeightsNon,
    /// `"Starting…"`
    Starting,
    /// `"Opening the connection port…"`
    OpeningConnectionPort,
    /// `"Translation languages"`
    TranslationLanguages,
    /// `"Interface language"`
    InterfaceLanguage,
    /// `"Light or dark"`
    LightDark,
    /// `"Enter the API key for this address."`
    EnterApiKeyAddress,
    /// `"Text in images is sent to {host}. Images stay on this computer."`
    TextImagesSentImagesStayComputer { host: String },
    /// `"Save"`
    Save,
    /// `"Deletes the saved API key and turns API mode off."`
    DeletesSavedApiKeyTurnsApi,
    /// `"schema JSON"`
    SchemaJson,
    /// `"JSON"`
    Json,
    /// `"plain text"`
    PlainText,
    /// `"Connected: {model} answered in the expected format ({format}). The check saved nothing."`
    ConnectedAnsweredExpectedFormatCheckSaved { model: String, format: String },
    /// `"The models are not running"`
    ModelsNotRunning,
    /// `"Check the model"`
    CheckModel,
    /// `"Translate"`
    Translate,
    /// `"Loads once there is a translation model"`
    LoadsOnceThereTranslationModel,
    /// `"Waiting to load"`
    WaitingLoad,
    /// `"Could not start the engine: {error}"`
    CouldNotStartEngine { error: String },
    /// `"The engine has stopped. Reopen the app to save."`
    EngineHasStoppedReopenAppSave,
    /// `"The engine has stopped. Reopen the app to try again."`
    EngineHasStoppedReopenAppTry,
    /// `"The engine has stopped. Reopen the app to download."`
    EngineHasStoppedReopenAppDownload,
    /// `"Could not finish checking the saved key file."`
    CouldNotFinishCheckingSavedKey,
    /// `"The saved key file cannot be used on this computer or account. Enter the key again or click Remove key."`
    SavedKeyFileCannotUsedComputer,
    /// `"Could not finish checking the API settings. Reopen the app to try again."`
    CouldNotFinishCheckingApiSettings,
    /// `"Writing the API answer format was interrupted."`
    WritingApiAnswerFormatInterrupted,
    /// `"Cannot translate yet: choose a GGUF or set up the API again in Models → Translation."`
    CannotTranslateYetChooseGgufSet,
    /// `"The translation model file changed or is gone since the last Save. Click Save to check it again before translating."`
    TranslationModelFileChangedGoneSince,
    /// `"The connection port for the extension stopped: {error}"`
    ConnectionPortExtensionStopped { error: String },
    /// `"The last Save was cut off halfway; the configuration before it was restored."`
    LastSaveCutOffHalfwayConfiguration,
    /// `"The saved model settings are missing. Open Models → Translation to save the settings again."`
    SavedModelSettingsMissingOpenModels,
    /// `"Could not finish reading the saved configuration: {error}"`
    CouldNotFinishReadingSavedConfiguration { error: String },
    /// `"Could not finish loading the API token ledger. Reopen the app to try again."`
    CouldNotFinishLoadingApiToken,
    /// `"Model catalog files are missing from the reader folder. Extract the whole Manga Lens ZIP again."`
    ModelCatalogFilesMissingFromReader,
    /// `"Could not confirm that the settings were restored. Reopen the app to recover them before translating."`
    CouldNotConfirmSettingsWereRestored,
    /// `"API mode is off: {reason}"`
    ApiModeOff { reason: String },
    /// `"Could not read the translation model file ({reason}). Check the file, then click Try again."`
    CouldNotReadTranslationModelFile { reason: String },
    /// `"Running: CPU"`
    RunningCpu,
    /// `"The API settings file just saved is missing. Open Models → Translation to set up the API again."`
    ApiSettingsFileJustSavedMissing,
    /// `"Could not finish reading the API settings after Save. Reopen the app to try again."`
    CouldNotFinishReadingApiSettings,
    /// `"An image is being translated. Wait for it to finish, then click Save again."`
    ImageBeingTranslatedWaitFinishThen,
    /// `"Saving changes"`
    SavingChanges,
    /// `"Not saved. The configuration in use did not change."`
    NotSavedConfigurationUseDidNot,
    /// `"Internal error while checking the model: {error}"`
    InternalErrorWhileCheckingModel { error: String },
    /// `"The previous check is still waiting for the provider. Try again in a few seconds."`
    PreviousCheckStillWaitingProviderTry,
    /// `"Could not find where the app is: {error}"`
    CouldNotFindWhereApp { error: String },
    /// `"The app folder next to MangaLens.exe is missing. Extract the whole Manga Lens ZIP again and open MangaLens.exe there."`
    AppFolderNextMangalensExeMissing,
    /// `"Saving the configuration. Close the app once it is done."`
    SavingConfigurationCloseAppOnceDone,
    /// `"Some preferences changed right before closing may not have been saved."`
    SomePreferencesChangedRightBeforeClosing,
    /// `"The window stopped on an error: {error}"`
    WindowStoppedError { error: String },
    /// `"Could not open the window: {error}"`
    CouldNotOpenWindow { error: String },
    /// `"Could not start the preferences writer thread: {error}"`
    CouldNotStartPreferencesWriterThread { error: String },
    /// `"Cancelled."`
    Cancelled,
    /// `"The engine hit an internal error and stopped. Close and reopen Manga Lens to continue."`
    EngineHitInternalErrorStoppedClose,
    /// `"{name} stopped unexpectedly. Click Restart."`
    StoppedUnexpectedlyClickRestart { name: String },
    /// `"Switch to API mode to replace the API key."`
    SwitchApiModeReplaceApiKey,
    /// `"Choose Replace key to enter a new API key."`
    ChooseReplaceKeyEnterNewApi,
    /// `"Choose the GGUF file of the translation model."`
    ChooseGgufFileTranslationModel,
    /// `"This model supports at most {limit} tokens of context."`
    ModelSupportsAtMostTokensContext { limit: String },
    /// `"The \"Your API\" tab has unsaved changes. Go back to that tab to save them, or click Discard."`
    YourApiTabHasUnsavedChanges,
    /// `"The \"Local model\" tab has unsaved changes. Go back to that tab to save them, or click Discard."`
    LocalModelTabHasUnsavedChanges,
    /// `"Removing the key is saved on its own. Put the other settings back as saved, press Save to remove the key, then change them again."`
    RemovingKeySavedOwnPutOther,
    /// `"Not saved. {kept}"`
    NotSaved { kept: String },
    /// `"The configuration in use did not change."`
    ConfigurationUseDidNotChange,
    /// `"The previous configuration was restored and runs as before; your draft is kept for editing."`
    PreviousConfigurationRestoredRunsAsBefore,
    /// `"Nothing was written; your draft is kept for editing."`
    NothingWrittenYourDraftKeptEditing,
    /// `"The previous configuration was restored but could not be reloaded because the translation model file changed or is gone. Click Save to check it again."`
    PreviousConfigurationRestoredButCouldNot,
    /// `"The previous configuration was restored but could not be reloaded: {reason}"`
    PreviousConfigurationRestoredButCouldNot2 { reason: String },
    /// `"The configuration file could not be restored ({reason}). Close the app; it restores the file at the next start."`
    ConfigurationFileCouldNotRestoredClose { reason: String },
    /// `"The configuration file operation was interrupted: {error}"`
    ConfigurationFileOperationInterrupted { error: String },
    /// `"Could not write or read {path}: {source}"`
    CouldNotWriteRead { path: String, source: String },
    /// `"The journal of an unfinished Save ({e0}) is broken. The file is kept for checking; the current configuration stays in use."`
    JournalUnfinishedSaveBrokenFileKept { e0: String },
    /// `"{path} is a folder, not a configuration file. Rename or move that folder, then save again."`
    FolderNotConfigurationFileRenameMove { path: String },
    /// `"{path} is not a valid temporary folder (it may be a link or file). Rename or move it, then try again."`
    NotValidTemporaryFolderMayLink { path: String },
    /// `"Temporary file {path} is held open by another program, so Save cannot continue. Close the program using that file, then save again."`
    TemporaryFileHeldOpenByAnother { path: String },
    /// `"{path} is too large and this Save does not rewrite it, so nothing was saved. Click Save again."`
    TooLargeSaveDoesNotRewrite { path: String },
    /// `"Open {page} (the button below opens it)."`
    OpenButtonBelowOpens { page: String },
    /// `"Click “Load Temporary Add-on…”, then choose the manifest.json file below."`
    ClickLoadTemporaryAddThenChoose,
    /// `"Open a comic page and click Translate on an image. Firefox removes temporary add-ons when it closes; load it again the same way next time."`
    OpenComicPageClickTranslateImage,
    /// `"Open {page} and turn on Developer mode."`
    OpenTurnDeveloperMode { page: String },
    /// `"Click “Load unpacked”, then choose the extension folder below."`
    ClickLoadUnpackedThenChooseExtension,
    /// `"Open a comic page and click Translate on an image."`
    OpenComicPageClickTranslateImage2,
    /// `"Could not open {browser}. Open it yourself and type {page} in the address bar."`
    CouldNotOpenOpenYourselfType { browser: String, page: String },
    /// `"Could not open {path}."`
    CouldNotOpen { path: String },
    /// `"Could not copy: another program holds the clipboard. Try again."`
    CouldNotCopyAnotherProgramHolds,
    /// `"Choose the translation model file (GGUF)"`
    ChooseTranslationModelFileGguf,
    /// `"Manga Lens in this folder is already open. Use that window, or close it first."`
    MangaLensFolderAlreadyOpenUse,
    /// `"Could not create the data folder {folder}: {error}"`
    CouldNotCreateDataFolder { folder: String, error: String },
    /// `"Could not open {path}: {error}"`
    CouldNotOpen2 { path: String, error: String },
    /// `"Could not lock {path}: {error}"`
    CouldNotLock { path: String, error: String },
    /// `"Could not write {path}: {error}"`
    CouldNotWrite { path: String, error: String },
    /// `"The folder contains a link (junction or symlink). Not deleted automatically; check it and delete it in File Explorer."`
    FolderContainsLinkJunctionSymlinkNot,
    /// `"Manga Lens sits at the root of a drive. Not deleted automatically."`
    MangaLensSitsAtRootDrive,
    /// `"Manga Lens is open. Close the app, then run Uninstall.exe again."`
    MangaLensOpenCloseAppThen,
    /// `"Could not check whether Manga Lens is open ({path}: {error}). Nothing was deleted."`
    CouldNotCheckWhetherMangaLens { path: String, error: String },
    /// `"This folder does not look like a portable Manga Lens. Nothing was deleted."`
    FolderDoesNotLookLikePortable,
    /// `"Could not read the folder {folder}: {error}. Nothing was deleted."`
    CouldNotReadFolderNothingDeleted { folder: String, error: String },
    /// `"The folder holds data that is not part of Manga Lens ({name}). Not deleted automatically; move that data elsewhere first."`
    FolderHoldsDataNotPartManga { name: String },
    /// `"Could not delete {path}: {error}. Close the program using it, then run Uninstall.exe again to finish."`
    CouldNotDeleteCloseProgramUsing { path: String, error: String },
    /// `"The main part of Manga Lens was removed. PowerShell could not run the last step (Windows restricts it, or it did not respond). Close this box, then in the folder\n\n{folder}\n\ndelete Uninstall.exe, portable-manifest.json and uninstall-in-progress (and desktop.ini, Thumbs.db if present) in File Explorer, then the folder once it is empty."`
    MainPartMangaLensRemovedPowershell { folder: String },
    /// `"Manga Lens was removed.\n\nGGUF files you chose outside the app are still there. Remove the extension in your browser if you no longer use it."`
    MangaLensRemovedNNggufFiles,
    /// `"Not fully removed: "`
    NotFullyRemoved,
    /// `"Uninstall.exe had not ended after 30 seconds, so nothing more was deleted. Run Uninstall.exe again."`
    UninstallExeHadNotEndedAfter,
    /// `"\n\nThe main part was removed. In the folder, you can delete portable-manifest.json, uninstall-in-progress, desktop.ini and Thumbs.db in File Explorer if they are still there, then the folder once it is empty."`
    NNtheMainPartRemovedFolder,
    /// `"the folder still holds something that is not part of Manga Lens, so it was kept: "`
    FolderStillHoldsSomethingNotPart,
    /// `"Uninstall Manga Lens"`
    UninstallMangaLens,
    /// `"Checking the Manga Lens folder…"`
    CheckingMangaLensFolder,
    /// `"Nothing is deleted yet. Close this window to cancel."`
    NothingDeletedYetCloseWindowCancel,
    /// `"Removing Manga Lens…"`
    RemovingMangaLens,
    /// `"Do not turn off the computer. This window closes by itself when done, then Manga Lens tells you the result."`
    DoNotTurnOffComputerWindow,
    /// `"Uninstall Manga Lens?"`
    UninstallMangaLens2,
    /// `"Delete Manga Lens and everything in its folder:\n\n{folder}\n\nThat includes the configuration, the translation cache, logs and the default model if it was downloaded. GGUF files you chose outside this folder are kept. Remove the extension in your browser separately.\n\nDeleting can take a while; Manga Lens tells you when it is done.\n\nContinue?"`
    DeleteMangaLensEverythingFolderN { folder: String },
    /// `"The uninstall window could not open, so nothing was deleted."`
    UninstallWindowCouldNotOpenSo,
    /// `"Cancel"`
    Cancel,
    /// `"Uninstall"`
    Uninstall,
    /// `"Enter a whole number, for example 8192."`
    EnterWholeNumberExample,
    /// `"Enter a whole number, for example 2048."`
    EnterWholeNumberExample2,
    /// `"Enter a number, for example 0.2."`
    EnterNumberExample,
    /// `"Enter a whole number, for example 200000, or leave it empty."`
    EnterWholeNumberExampleLeaveEmpty,
    /// `"The \"Local model\" tab has a field that is not valid. Go back to that tab to fix it, or click Discard."`
    LocalModelTabHasFieldNot,
    /// `"The \"Your API\" tab has a field that is not valid. Go back to that tab to fix it, or click Discard."`
    YourApiTabHasFieldNot,
    /// `"About {n} tokens used today"`
    AboutTokensUsedToday { n: String },
    /// `"{n} tokens used today"`
    TokensUsedToday { n: String },
    /// `"Configuration not saved yet"`
    ConfigurationNotSavedYet,
    /// `"The translation model file changed since the last Save"`
    TranslationModelFileChangedSinceLast,
    /// `"1 change"`
    Change,
    /// `"{n} changes"`
    Changes { n: String },
    /// `"the translation model"`
    TranslationModel,
    /// `"text detection"`
    TextDetection,
    /// `"text reading"`
    TextReading,
    /// `"background restoration"`
    BackgroundRestoration,
    /// `"Tests the API connection, then saves; the image-processing models usually stay loaded."`
    TestsApiConnectionThenSavesImage,
    /// `"Loads the image-processing models and tests the API connection before use."`
    LoadsImageProcessingModelsTestsApi,
    /// `"Loads the chosen models and tries them before use."`
    LoadsChosenModelsTriesThemBefore,
    /// `"Reloads {parts} and tries it before use."`
    ReloadsTriesBeforeUse { parts: String },
    /// `"Choose the GGUF file of the translation model before saving."`
    ChooseGgufFileTranslationModelBefore,
    /// `"Fix the field with an error before saving."`
    FixFieldWithErrorBeforeSaving,
    /// `"Translating {pending} image(s). You can save once they finish."`
    TranslatingImageSYouCanSave { pending: String },
    /// `"Save and load models"`
    SaveLoadModels,
    /// `"Save and reload"`
    SaveReload,
    /// `"Detect"`
    Detect,
    /// `"Read"`
    Read,
    /// `"Restore"`
    Restore,
    /// `"Not running"`
    NotRunning,
    /// `"Loading…"`
    Loading,
    /// `"Running"`
    Running,
    /// `"Error"`
    Error,
    /// `"Choose a translation model to start"`
    ChooseTranslationModelStart,
    /// `"The extension connects to 127.0.0.1:{port}"`
    ExtensionConnects { port: String },
    /// `"The connection port is not open"`
    ConnectionPortNotOpen,
    /// `"No image is being translated. This port listens on this computer only."`
    NoImageBeingTranslatedPortListens,
    /// `"Translating {pending} image(s). This port listens on this computer only."`
    TranslatingImageSPortListensComputer { pending: String },
    /// `"Japanese"`
    Japanese,
    /// `"Vietnamese"`
    Vietnamese,
    /// `"English"`
    English,
    /// `"Korean"`
    Korean,
    /// `"Chinese"`
    Chinese,
    /// `"French"`
    French,
    /// `"German"`
    German,
    /// `"Spanish"`
    Spanish,
    /// `"Thai"`
    Thai,
    /// `"Indonesian"`
    Indonesian,
    /// `"Text reading does not support it yet"`
    TextReadingDoesNotSupportYet,
    /// `"Ready to translate"`
    ReadyTranslate,
    /// `"Loading models ({n}/{total})"`
    LoadingModels { n: String, total: String },
    /// `"Loading and testing the models…"`
    LoadingTestingModels,
    /// `"Your API is ready to translate."`
    YourApiReadyTranslate,
    /// `"Enter the connection details, then click Save and test connection."`
    EnterConnectionDetailsThenClickSave,
    /// `"The API is not running."`
    ApiNotRunning,
    /// `"Downloading the default model. Once done, click Load the models."`
    DownloadingDefaultModelOnceDoneClick,
    /// `"The model translates the comic's text into the language you choose. Use a GGUF file you already have, or download the default model."`
    ModelTranslatesComicSTextInto,
    /// `"{name} is chosen. Click Load the models to load and test it."`
    ChosenClickLoadModelsLoadTest { name: String },
    /// `"{name} is running."`
    Running2 { name: String },
    /// `"The models are not running."`
    ModelsNotRunning2,
    /// `"Saved in {folder} · needs {size}"`
    SavedNeeds { folder: String, size: String },
    /// `"{place} · drive {drive} has only {free} free. Free up drive {drive} or choose a GGUF file you have."`
    DriveHasOnlyFreeFreeUp { place: String, drive: String, free: String },
    /// `"{place} · drive {drive} has {free} free."`
    DriveHasFree { place: String, drive: String, free: String },
    /// `"{size} GB RAM"`
    GbRam { size: String },
    /// `"no GPU found"`
    NoGpuFound,
    /// `"GPU {name} ({size} GB of its own)"`
    GpuGbOwn { name: String, size: String },
    /// `"This computer: {parts}."`
    Computer { parts: String },
    /// `"API: {host}"`
    Api { host: String },
    /// `"Running: CPU (no usable GPU)"`
    RunningCpuNoUsableGpu,
    /// `"Running: {gpu}"`
    Running3 { gpu: String },
    /// `"Running: {gpu} for {done}/{all} layers, the rest on the CPU"`
    RunningLayersRestCpu { gpu: String, done: String, all: String },
    /// `"Running; could not tell GPU or CPU"`
    RunningCouldNotTellGpuCpu,
    /// `"CTD runs on the CPU only"`
    CtdRunsCpuOnly,
    /// `"no usable GPU"`
    NoUsableGpu,
    /// `"Manga OCR runs on the CPU only"`
    MangaOcrRunsCpuOnly,
    /// `"{text}; a page over the GPU limit is read on the CPU"`
    PageOverGpuLimitReadCpu { text: String },
    /// `"Running: CPU ({why})"`
    RunningCpu2 { why: String },
    GpuStoppedReopenApp,
    /// `"Running: GPU (CUDA)"`
    RunningGpuCuda,
    /// `"Running: GPU (DirectML)"`
    RunningGpuDirectml,
    /// `"Running: GPU (Vulkan)"`
    RunningGpuVulkan,
    /// `"Running: GPU"`
    RunningGpu,
    /// `"Checking {name} before use…"`
    CheckingBeforeUse { name: String },
    /// `"Downloading {name}: {done} / {total} ({percent} %)"`
    Downloading { name: String, done: String, total: String, percent: String },
    /// `"Invalid JSON."`
    InvalidJson,
    /// `"The request does not match the app's API v5 ({e0}). Update the extension from the app's folder."`
    RequestDoesNotMatchAppS { e0: String },
    /// `"Invalid language."`
    InvalidLanguage,
    /// `"The image must be PNG, JPEG or WebP in base64."`
    ImageMustPngJpegWebpBase,
    /// `"The image is over the 20 MB limit."`
    ImageOverMbLimit,
    /// `"The image content does not match its declared format."`
    ImageContentDoesNotMatchDeclared,
    /// `"Could not read the image size."`
    CouldNotReadImageSize,
    /// `"Images can be at most 16,384 pixels on each side. Split long scrolling images."`
    ImagesCanAtMostPixelsEach,
    /// `"The image is over the 40-megapixel limit."`
    ImageOverMegapixelLimit,
    /// `"Today's cap of {cap} tokens is reached."`
    TodaySCapTokensReached { cap: String },
    /// `"The count of tokens used could not be read, so nothing is sent to the API today."`
    CountTokensUsedCouldNotRead,
    /// `"Too many API requests at once."`
    TooManyApiRequestsAtOnce,
    /// `"Could not record the tokens used: {e0}"`
    CouldNotRecordTokensUsed { e0: String },
    /// `"Could not connect to the provider."`
    CouldNotConnectProvider,
    /// `"The provider did not answer within 180 seconds."`
    ProviderDidNotAnswerWithinSeconds,
    /// `"The connection to the provider broke off."`
    ConnectionProviderBrokeOff,
    /// `"The provider redirected to another address (HTTP {status}); the app does not follow. Check the address."`
    ProviderRedirectedAnotherAddressHttpApp { status: String },
    /// `"The provider's answer is larger than 2 MB."`
    ProviderSAnswerLargerThanMb,
    /// `"The key is wrong or not allowed (HTTP {status})."`
    KeyWrongNotAllowedHttp { status: String },
    /// `"The provider has no such model or address (HTTP {status})."`
    ProviderHasNoSuchModelAddress { status: String },
    /// `"The provider does not know this model name (HTTP {status}). Check the model name exactly as the provider's page shows it."`
    ProviderDoesNotKnowModelName { status: String },
    /// `"The provider does not accept the app's Max tokens: the value is too large for this model, or the model wants another parameter (such as max_completion_tokens on newer OpenAI models). Try a lower Max tokens in Models → Your API, or choose another model."`
    ProviderDoesNotAcceptAppS,
    /// `"The provider is limiting the rate (HTTP 429). Try again later."`
    ProviderLimitingRateHttpTryAgain,
    /// `"The account at the provider is out of quota or credit."`
    AccountAtProviderOutQuotaCredit,
    /// `"The provider refused to translate this content."`
    ProviderRefusedTranslateContent,
    /// `"This model does not support the JSON answer format the app asks for."`
    ModelDoesNotSupportJsonAnswer,
    /// `"The provider reported an invalid request (HTTP {status})."`
    ProviderReportedInvalidRequestHttp { status: String },
    /// `"The provider had an error (HTTP {status}). Try again later."`
    ProviderHadErrorHttpTryAgain { status: String },
    /// `"The provider answered with an unexpected status (HTTP {status})."`
    ProviderAnsweredWithUnexpectedStatusHttp { status: String },
    /// `"The provider did not answer with JSON."`
    ProviderDidNotAnswerWithJson,
    /// `"The provider's answer contained your key, so it was dropped. Change the key and check this provider."`
    ProviderSAnswerContainedYourKey,
    /// `"Could not set up HTTPS."`
    CouldNotSetUpHttps,
    /// `"Stopped before sending."`
    StoppedBeforeSending,
    /// `"The API address must be saved in its canonical form."`
    ApiAddressMustSavedCanonicalForm,
    /// `"The API model name must be 1 to 200 printable ASCII characters with no spaces."`
    ApiModelNameMustPrintableAscii,
    /// `"The maximum tokens per request must be between 1 and 32768."`
    MaximumTokensPerRequestMustBetween,
    /// `"The temperature must be a finite number between 0 and 2."`
    TemperatureMustFiniteNumberBetween,
    /// `"The daily token cap must be at least 1."`
    DailyTokenCapMustAtLeast,
    /// `"The API configuration ID must be exactly 32 lowercase hexadecimal characters."`
    ApiConfigurationIdMustExactlyLowercase,
    /// `"The API configuration version is not supported."`
    ApiConfigurationVersionNotSupported,
    /// `"The API configuration file contains invalid JSON."`
    ApiConfigurationFileContainsInvalidJson,
    /// `"Could not read or write the API configuration: {cause}"`
    CouldNotReadWriteApiConfiguration { cause: String },
    /// `"The address is not valid."`
    AddressNotValid,
    /// `"The address is longer than 2048 characters."`
    AddressLongerThanCharacters,
    /// `"The address contains spaces or control characters."`
    AddressContainsSpacesControlCharacters,
    /// `"The address must start with https://."`
    AddressMustStartWithHttps,
    /// `"http:// works only with 127.0.0.1 or [::1] (an app on this machine). Use https:// for any other service."`
    HttpWorksOnlyWithAppMachine,
    /// `"The address must not contain a user name or password."`
    AddressMustNotContainUserName,
    /// `"The address must not have a ?… or #… part."`
    AddressMustNotHavePart,
    /// `"The address has no path, for example /v1/chat/completions."`
    AddressHasNoPathExampleV,
    /// `"Port 0 cannot be used."`
    PortCannotUsed,
    /// `"A key is letters, digits and symbols, no spaces, at most 1024 characters."`
    KeyLettersDigitsSymbolsNoSpaces,
    /// `"The saved key belonged to another address, so it was deleted. Enter the key again."`
    SavedKeyBelongedAnotherAddressSo,
    /// `"The saved key could not be read (the folder may come from another Windows account), so it was deleted. Enter the key again."`
    SavedKeyCouldNotReadFolder,
    /// `"Could not save or delete the key: {e0}"`
    CouldNotSaveDeleteKey { e0: String },
    /// `"Could not read the saved key file ({error}). Close the program holding it, then try again."`
    CouldNotReadSavedKeyFile { error: String },
    /// `"Consent is required for this configuration. Open Models → Translation to turn API mode on again."`
    ConsentRequiredConfigurationOpenModelsTranslation,
    /// `"{reason} Open Models → Translation to fix the API settings."`
    OpenModelsTranslationFixApiSettings { reason: String },
    /// `"No key is saved for this address. Open Models → Translation to enter the key again."`
    NoKeySavedAddressOpenModels,
    /// `"{reason} Open Models → Translation to check the key."`
    OpenModelsTranslationCheckKey { reason: String },
    /// `"{reason} Reopen the app to try again."`
    ReopenAppTryAgain { reason: String },
    /// `"The provider accepts none of the JSON answer formats the app uses."`
    ProviderAcceptsNoneJsonAnswerFormats,
    /// `"No API key is saved for this address. Click Replace key and enter a key to test."`
    NoApiKeySavedAddressClick,
    /// `"{label}: a list of at most 300 regions is needed."`
    ListAtMostRegionsNeeded { label: String },
    /// `"{label}: text missing or over 4,000 characters."`
    TextMissingOverCharacters { label: String },
    /// `"Detector: duplicate or invalid region ID."`
    DetectorDuplicateInvalidRegionId,
    /// `"Detector: invalid coordinates for {id}."`
    DetectorInvalidCoordinates { id: String },
    /// `"Detector: region {id} is outside the image."`
    DetectorRegionOutsideImage { id: String },
    /// `"Detector: invalid text line {id}."`
    DetectorInvalidTextLine { id: String },
    /// `"Detector: a text line has several parent regions or an invalid ID."`
    DetectorTextLineHasSeveralParent,
    /// `"Detector: line {line_id} is outside its parent region."`
    DetectorLineOutsideParentRegion { line_id: String },
    /// `"Detector: line {line_id} is empty."`
    DetectorLineEmpty { line_id: String },
    /// `"Detector: invalid OCR column {id}."`
    DetectorInvalidOcrColumn { id: String },
    /// `"Detector: OCR column {id} does not cover its region or overlaps."`
    DetectorOcrColumnDoesNotCover { id: String },
    /// `"Detector: OCR column {id} does not cover the whole region."`
    DetectorOcrColumnDoesNotCover2 { id: String },
    /// `"{label}: duplicate or unmatched region IDs."`
    DuplicateUnmatchedRegionIds { label: String },
    /// `"OCR: invalid list of skipped regions."`
    OcrInvalidListSkippedRegions,
    /// `"OCR could not read any region on the page."`
    OcrCouldNotReadAnyRegion,
    /// `"OCR: invalid list of alternative readings."`
    OcrInvalidListAlternativeReadings,
    /// `"Translation"`
    Translation,
    /// `"Background restoration: invalid data."`
    BackgroundRestorationInvalidData,
    /// `"Background restoration: a patch is outside the image."`
    BackgroundRestorationPatchOutsideImage,
    /// `"Background restoration: invalid or oversized PNG."`
    BackgroundRestorationInvalidOversizedPng,
    /// `"reader/translator-lock.json is missing or broken. Extract the whole Manga Lens ZIP again."`
    ReaderTranslatorLockJsonMissingBroken,
    /// `"The system's curl was not found ({e0})."`
    SystemSCurlNotFound { e0: String },
    /// `"The download failed (code {e0}). Check the connection and download again; what was already downloaded is kept."`
    DownloadFailedCodeCheckConnectionDownload { e0: String },
    /// `"The download server has a problem (HTTP {e0}). Try again later; what was already downloaded is kept."`
    DownloadServerHasProblemHttpTry { e0: String },
    /// `"The download source no longer offers the default model (HTTP {e0}). Click \"Choose a GGUF file\" to use another GGUF file."`
    DownloadSourceNoLongerOffersDefault { e0: String },
    /// `"The server sent more than the pinned size, so the app stopped and deleted the download. Download again."`
    ServerSentMoreThanPinnedSize,
    /// `"The downloaded file had the wrong size or checksum and was deleted. Download again."`
    DownloadedFileHadWrongSizeChecksum,
    /// `"Could not write the model file: {e0}"`
    CouldNotWriteModelFile { e0: String },
    /// `"Download cancelled. What was already downloaded is kept for next time."`
    DownloadCancelledWhatAlreadyDownloadedKept,
    /// `"Could not read the model file: {e0}"`
    CouldNotReadModelFile { e0: String },
    /// `"Choose a .gguf file. The app does not take ONNX, safetensors or programs."`
    ChooseGgufFileAppDoesNot,
    /// `"The file is not GGUF v3. Choose a newer GGUF of the model."`
    FileNotGgufVChooseNewer,
    /// `"The GGUF file is cut short or its metadata is over 32 MiB."`
    GgufFileCutShortMetadataOver,
    /// `"Invalid GGUF file: {e0}."`
    InvalidGgufFile { e0: String },
    /// `"The model is split into several GGUF files. Choose a single-file version."`
    ModelSplitIntoSeveralGgufFiles,
    /// `"The model needs a chat template inside the GGUF (at most 128 KiB)."`
    ModelNeedsChatTemplateInsideGguf,
    /// `"The model has no context_length or a context under 2048 tokens."`
    ModelHasNoContextLengthContext,
    /// `"The model file changed during the check. Wait until it is fully copied, then save again."`
    ModelFileChangedDuringCheckWait,
    /// `"Model check cancelled."`
    ModelCheckCancelled,
    /// `"invalid GGUF path."`
    InvalidGgufPath,
    /// `"invalid GGUF sha256."`
    InvalidGgufSha,
    /// `"the model context is under 2048 tokens."`
    ModelContextUnderTokens,
    /// `"Invalid task ID."`
    InvalidTaskId,
    /// `"Waiting for its turn…"`
    WaitingTurn,
    /// `"Waiting for its turn: {label}"`
    WaitingTurn2 { label: String },
    /// `"The queue is full. Wait for the earlier images to finish."`
    QueueFullWaitEarlierImagesFinish,
    /// `"The app is saving its configuration or closing. Try again in a moment."`
    AppSavingConfigurationClosingTryAgain,
    /// `"The models are not ready. Open Manga Lens and wait until the status strip says Ready."`
    ModelsNotReadyOpenMangaLens,
    /// `"The app's way of translating just changed. Check the label, then click Translate again."`
    AppSWayTranslatingJustChanged,
    /// `"Too many images are going to the API. Try again in {n} seconds."`
    TooManyImagesGoingApiTry { n: String },
    /// `"Reading and translating the image…"`
    ReadingTranslatingImage,
    /// `"The task stopped before it finished. Translate the image again."`
    TaskStoppedBeforeFinishedTranslateImage,
    /// `"Translated."`
    Translated,
    /// `"Something went wrong."`
    SomethingWentWrong,
    /// `"No Manga Lens configuration in this folder. Choose the folder of the old version (with MangaLens.exe, app or .runtime)."`
    NoMangaLensConfigurationFolderChoose,
    /// `"The old translation model path points to the network ({path}). The app does not open network paths from an old version; choose the GGUF file again."`
    OldTranslationModelPathPointsNetwork { path: String },
    /// `"The translation model is inside the old version's folder. Before deleting that folder, copy the GGUF file elsewhere and choose it again."`
    TranslationModelInsideOldVersionS,
    /// `"The old translation model file is no longer at {path}. Choose the GGUF file again."`
    OldTranslationModelFileNoLonger { path: String },
    /// `"The old context, token or temperature settings were invalid; the defaults are used."`
    OldContextTokenTemperatureSettingsWere,
    /// `"The old text detection was CTD on the GPU; CTD runs on the CPU only, so Automatic is used."`
    OldTextDetectionCtdGpuCtd,
    /// `"This pairing request expired or was just replaced. Open the Manga Lens popup in the browser again."`
    PairingRequestExpiredJustReplacedOpen,
    /// `"This code belongs to an older request. Type the code the app shows now."`
    CodeBelongsOlderRequestTypeCode,
    /// `"The code is wrong, so the app ended this request. Press Pair to get a new code."`
    CodeWrongSoAppEndedRequest,
    /// `"Could not save the list of paired browsers: {e0}"`
    CouldNotSaveListPairedBrowsers { e0: String },
    /// `"Text detection found no text. You can add regions in the editor."`
    TextDetectionFoundNoTextYou,
    /// `"OCR could not read {count} text regions; they are left as they are, neither translated nor erased."`
    OcrCouldNotReadTextRegions { count: String },
    /// `"No background restoration: only outlined text is shown, nothing is painted over."`
    NoBackgroundRestorationOnlyOutlinedText,
    /// `"No background restoration: the page's text mask is too large (over 8 MB)."`
    NoBackgroundRestorationPageSText,
    /// `"No key is saved for this address. Enter the key in the app."`
    NoKeySavedAddressEnterKey,
    /// `"Could not read the API key."`
    CouldNotReadApiKey,
    /// `"Could not record the API request's token usage."`
    CouldNotRecordApiRequestS,
    /// `"The task recording API token usage was interrupted."`
    TaskRecordingApiTokenUsageInterrupted,
    /// `"Could not encode the API request as JSON."`
    CouldNotEncodeApiRequestAs,
    /// `"Could not reserve tokens for the API request."`
    CouldNotReserveTokensApiRequest,
    /// `"Could not activate the API translation configuration."`
    CouldNotActivateApiTranslationConfiguration,
    /// `"Translating {count} passages…"`
    TranslatingPassages { count: String },
    /// `"Background restoration: the GPU stopped working. Choose Automatic or CPU for it in the app, or try again."`
    RestorerGpuFailed,
    /// `"{name} ran on the CPU instead of the chosen GPU. Choose Automatic or CPU in the app to continue."`
    RanCpuInsteadChosenGpuChoose { name: String },
    /// `"Could not confirm that {name} ran on the GPU. Choose Automatic or CPU in the app, or try again."`
    CouldNotConfirmRanGpuChoose { name: String },
    /// `"{name} could not confirm the device used for this page, so the result was not cached."`
    CouldNotConfirmDeviceUsedPage { name: String },
    /// `"{name} processed this page on a different device than expected, so the result was not cached."`
    ProcessedPageDifferentDeviceThanExpected { name: String },
    /// `"Finding text…"`
    FindingText,
    /// `"Reading {count} text regions…"`
    ReadingTextRegions { count: String },
    /// `"Removing the original text and restoring the background…"`
    RemovingOriginalTextRestoringBackground,
    /// `"Text detection gave no text mask for background restoration."`
    TextDetectionGaveNoTextMask,
    /// `"Text reading supports Japanese only for now."`
    TextReadingSupportsJapaneseOnlyNow,
    /// `"The translation must be into another language than the comic's."`
    TranslationMustIntoAnotherLanguageThan,
    /// `"Could not save the preferences: {reason}"`
    CouldNotSavePreferences { reason: String },
    /// `"The app is closing; preferences are no longer saved."`
    AppClosingPreferencesNoLongerSaved,
    /// `"The preference timestamp is in the future; not applied."`
    PreferenceTimestampFutureNotApplied,
    /// `"The system clock is invalid; preferences could not be saved."`
    SystemClockInvalidPreferencesCouldNot,
    /// `"Could not read {file} ({problem}); using the defaults."`
    CouldNotReadUsingDefaults { file: String, problem: String },
    /// `"A time in {file} was in the future (was the clock moved back?); it was reset and the choices were kept."`
    TimeFutureClockMovedBackReset { file: String },
    /// `"{e0} is missing or broken. Extract the whole Manga Lens ZIP again into a new folder."`
    MissingBrokenExtractWholeMangaLens { e0: String },
    /// `"The app folder path cannot be read as Unicode: {e0}"`
    AppFolderPathCannotReadAs { e0: String },
    /// `"Could not write {path}: {source}"`
    CouldNotWrite2 { path: String, source: String },
    /// `"Connection ports 8767–8770 are busy. Close the other Manga Lens that is open, then try again; the app does not stop other programs."`
    ConnectionPortsBusyCloseOtherManga,
    /// `"Could not open the connection port for the extension: {error}"`
    CouldNotOpenConnectionPortExtension { error: String },
    /// `"Invalid Host."`
    InvalidHost,
    /// `"Only the Manga Lens extension may use this API."`
    OnlyMangaLensExtensionMayUse,
    /// `"The extension does not match this version of the app. Install the extension again from the app's folder."`
    ExtensionDoesNotMatchVersionApp,
    /// `"The client protocol header is missing."`
    ClientProtocolHeaderMissing,
    /// `"Method not allowed."`
    MethodNotAllowed,
    /// `"This browser is not paired with the app. Open the Manga Lens popup to pair."`
    BrowserNotPairedWithAppOpen,
    /// `"The request does not match this app session. Try again."`
    RequestDoesNotMatchAppSession,
    /// `"The task expired or the app restarted. Translate the image again."`
    TaskExpiredAppRestartedTranslateImage,
    /// `"No such API."`
    NoSuchApi,
    /// `"Sending took too long. Try again."`
    SendingTookTooLongTryAgain,
    /// `"Could not read the request body."`
    CouldNotReadRequestBody,
    /// `"Could not open the request. Install the extension again from the app's folder."`
    CouldNotOpenRequestInstallExtension,
    /// `"Could not build the reply."`
    CouldNotBuildReply,
    /// `"The nonce is missing."`
    NonceMissing,
    /// `"The pairing key is missing."`
    PairingKeyMissing,
    /// `"Two extensions asked to connect at the same time, so the app refused both. Check your installed extensions; then press Got it in the app and press Try again in the browser."`
    TwoExtensionsAskedConnectAtSame,
    /// `"The app paused pairing after several wrong codes. Open Manga Lens and press Reopen pairing."`
    AppPausedPairingAfterSeveralWrong,
    /// `"Could not save the list of paired browsers."`
    CouldNotSaveListPairedBrowsers2,
    /// `"Content-Length is missing."`
    ContentLengthMissing,
    /// `"The image is over the 20 MB limit (about 27 MB once base64 encoded)."`
    ImageOverMbLimitAboutMb,
    /// `"The app is receiving other images. Try again in a moment."`
    AppReceivingOtherImagesTryAgain,
    /// `"Invalid preferences change."`
    InvalidPreferencesChange,
    /// `"Could not save the preferences."`
    CouldNotSavePreferences2,
    /// `"Enter a number from 256 to 32768."`
    EnterNumberFrom,
    /// `"A local address uses no key."`
    LocalAddressUsesNoKey,
    /// `"The full path to the GGUF file is needed."`
    FullPathGgufFileNeeded,
    /// `"Context from 2048 to 16384 tokens."`
    ContextFromTokens,
    /// `"From 256 to 4096 tokens and at most half the context."`
    FromTokensAtMostHalfContext,
    /// `"Temperature from 0 to 2."`
    TemperatureFrom,
    /// `"CTD runs on the CPU only. Choose Automatic or CPU, or use PP-OCRv6 small for the GPU."`
    CtdRunsCpuOnlyChooseAutomatic,
    /// `"Manga OCR runs on the CPU only. Choose Automatic or CPU, or use NAR R16 for the GPU."`
    MangaOcrRunsCpuOnlyChooseAutomatic,
    /// `"Could not read {path}: {source}"`
    CouldNotRead { path: String, source: String },
    /// `"The saved configuration ({path}) is broken or from another version: {reason} The file is kept; choose the configuration again and click Save to replace it."`
    SavedConfigurationBrokenFromAnotherVersion { path: String, reason: String },
    /// `"Could not write the configuration: {e0}"`
    CouldNotWriteConfiguration { e0: String },
    /// `"configuration version {version} is not supported."`
    ConfigurationVersionNotSupported { version: String },
    /// `"the context is over the model's limit of {limit} tokens."`
    ContextOverModelSLimitTokens { limit: String },
    /// `"Could not set up HTTPS: {e0}"`
    CouldNotSetUpHttps2 { e0: String },
    /// `"The translation was cut off at the token limit. Raise Max tokens in Models → Advanced or translate an image with less text."`
    TranslationCutOffAtTokenLimit,
    /// `"The translation was cut off at the token limit. Raise Max tokens in Models → Your API (reasoning models need more) or translate an image with less text."`
    TranslationCutOffAtTokenLimit2,
    /// `"The translation model refused to translate this content."`
    TranslationModelRefusedTranslateContent,
    /// `"The translation model did not return JSON text."`
    TranslationModelDidNotReturnJson,
    /// `"The translation model returned invalid JSON."`
    TranslationModelReturnedInvalidJson,
    /// `"Translation: duplicate or unmatched region IDs."`
    TranslationDuplicateUnmatchedRegionIds,
    /// `"The model answered in the wrong language: asked for {name} ({code}), found {found}. A retry was asked for and was still wrong; nothing was applied or cached. Try again or choose another translation model."`
    ModelAnsweredWrongLanguageAskedFound { name: String, code: String, found: String },
    /// `"timed out"`
    TimedOut,
    /// `"could not connect"`
    CouldNotConnect,
    /// `"the reply is over {e0} bytes"`
    ReplyOverBytes { e0: String },
    /// `"the reply is not JSON"`
    ReplyNotJson,
    /// `"the program on this port is not one of the app's workers"`
    ProgramPortNotOneAppS,
    /// `"could not verify which program holds this port, so nothing was sent"`
    CouldNotVerifyWhichProgramHolds,
    /// `"the worker is not running or is restarting, so nothing was sent"`
    WorkerNotRunningRestartingSoNothing,
    /// `"cancelled"`
    Cancelled2,
    /// `"HTTP error: {e0}"`
    HttpError { e0: String },
    /// `"Translation model: {error}."`
    TranslationModel2 { error: String },
    /// `"Internal port {port} of {name} is used by another program (maybe an older Manga Lens that is open). Close that program and try again; the app does not stop processes it did not start."`
    InternalPortUsedByAnotherProgram { port: String, name: String },
    /// `"Could not run {name}: {reason}. Extract the whole Manga Lens ZIP again into a new folder."`
    CouldNotRunExtractWholeManga { name: String, reason: String },
    /// `"{name} was not ready after {seconds} seconds. See {log}."`
    NotReadyAfterSecondsSee { name: String, seconds: String, log: String },
    /// `"Could not stop {name}: {reason}"`
    CouldNotStop { name: String, reason: String },
    /// `"Internal port {port} of {name} is answered by another program instead of the app. Close that program and try again."`
    InternalPortAnsweredByAnotherProgram { port: String, name: String },
    /// `"Could not verify which program holds internal port {port} of {name}, so the app sent nothing to it. Try again."`
    CouldNotVerifyWhichProgramHolds2 { port: String, name: String },
    /// `"No usable GPU for {name}: choose Automatic or CPU and save again."`
    NoUsableGpuChooseAutomaticCpu { name: String },
    /// `"Could not confirm that {name} is running on the GPU (device lines could not be read from the log): choose Automatic or CPU and save again, or click Try again."`
    CouldNotConfirmRunningGpuDevice { name: String },
    /// `"Could not confirm that {name} is running on the GPU: choose Automatic or CPU and save again, or click Try again."`
    CouldNotConfirmRunningGpuChoose { name: String },
    /// `"The translation model file is open for writing in another program. Wait until it finishes, then click Try again."`
    TranslationModelFileOpenWritingAnother,
    /// `"port {port} is still open"`
    PortStillOpen { port: String },
    /// `"{name} could not load: {reason}. Details in {log}."`
    CouldNotLoadDetails { name: String, reason: String, log: String },
    /// `"{name} stopped while loading. See {log}."`
    StoppedWhileLoadingSee { name: String, log: String },
    /// `"the process was still running after {seconds} seconds"`
    ProcessStillRunningAfterSeconds { seconds: String },
    /// `"The bundled Python runtime is missing. Extract the whole Manga Lens ZIP again into a new folder."`
    BundledPythonRuntimeMissingExtractWhole,
    /// `"Could not write the key for the translation model: {error}"`
    CouldNotWriteKeyTranslationModel { error: String },
    /// `"Exactly one bundled llama-server was expected. Extract the whole Manga Lens ZIP again into a new folder."`
    ExactlyOneBundledLlamaServerExpected,
    /// `"Worker preparation was interrupted: {error}"`
    WorkerPreparationInterrupted { error: String },
    /// `"{name} is not running."`
    NotRunning2 { name: String },
    /// `"{name} runs {running_model} · {running_device}, not the chosen {model} · {device}."`
    RunsNotChosen { name: String, running_model: String, running_device: String, model: String, device: String },
    /// `"{name} reported an error after loading."`
    ReportedErrorAfterLoading { name: String },
    /// `"The translation model is not running."`
    TranslationModelNotRunning,
    /// `"No translation model is chosen. Choose a GGUF or use your own API."`
    NoTranslationModelChosenChooseGguf,
    /// `"The API test step is not connected yet."`
    ApiTestStepNotConnectedYet,
    /// `"invalid model architecture name"`
    InvalidModelArchitectureName,
    /// `"model architecture missing"`
    ModelArchitectureMissing,
    /// `"tensor data missing"`
    TensorDataMissing,
    /// `"tensor offset not aligned"`
    TensorOffsetNotAligned,
    /// `"empty tensor"`
    EmptyTensor,
    /// `"invalid tensor dimensions"`
    InvalidTensorDimensions,
    /// `"invalid alignment"`
    InvalidAlignment,
    /// `"duplicate metadata key"`
    DuplicateMetadataKey,
    /// `"invalid tensor or metadata key count"`
    InvalidTensorMetadataKeyCount,
    /// `"unsupported metadata type"`
    UnsupportedMetadataType,
    /// `"metadata array too large"`
    MetadataArrayTooLarge,
    /// `"metadata arrays nested too deep"`
    MetadataArraysNestedTooDeep,
    /// `"metadata string is not UTF-8"`
    MetadataStringNotUtf,
    /// `"metadata string too long"`
    MetadataStringTooLong,
    /// `"empty or oversized file"`
    EmptyOversizedFile,
    /// `"Undo the changes"`
    UndoChanges,
    /// `"Restore the previous configuration and reload"`
    RestorePreviousConfigurationReload,
    /// `"Finish"`
    Finish,
    /// `"Try a translation"`
    TryTranslation,
    /// `"Try OCR"`
    TryOcr,
    /// `"Try text detection"`
    TryTextDetection,
    /// `"Load the models"`
    LoadModels,
    /// `"Write the configuration"`
    WriteConfiguration,
    /// `"Stop the engine"`
    StopEngine,
    /// `"The translation model"`
    TranslationModel3,
    /// `"Background restoration"`
    BackgroundRestoration2,
    /// `"Text detection"`
    TextDetection2,
    /// `"{label}: missing or extra regions compared to the input (needed {needed}, got {got})."`
    RegionCountDiffersFromInput { label: String, needed: String, got: String },
}

/// `text` in `lang`.
#[must_use]
pub fn render(lang: Lang, text: &Text) -> String {
    match lang {
        Lang::Vi => vi::render(text),
        Lang::En => en::render(text),
    }
}

/// `text` in the current language of this thread ([`i18n::current`]).
#[must_use]
pub fn say(text: &Text) -> String {
    render(i18n::current(), text)
}

/// A text renders in the current language of this thread, so a [`Text`] kept
/// in an error is shown in the language of the moment it is shown.
impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&say(self))
    }
}

/// An argument of a [`Text`], written out as it is shown.
#[must_use]
pub fn arg(value: &impl fmt::Display) -> String {
    value.to_string()
}
