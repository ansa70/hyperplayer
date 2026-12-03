import { useEffect } from "react";
import { BrowserRouter, Route, Routes } from "react-router";
import { Shell } from "./layout/Shell.tsx";
import { Album } from "./pages/Album.tsx";
import { Albums } from "./pages/Albums.tsx";
import { Artist } from "./pages/Artist.tsx";
import { History } from "./pages/History.tsx";
import { Favourites } from "./pages/Favourites.tsx";
import { Home } from "./pages/Home.tsx";
import { Lyrics } from "./pages/Lyrics.tsx";
import { Login } from "./pages/Login.tsx";
import { Playlist } from "./pages/Playlist.tsx";
import { Playlists } from "./pages/Playlists.tsx";
import { Queue } from "./pages/Queue.tsx";
import { Radio } from "./pages/Radio.tsx";
import { Search } from "./pages/Search.tsx";
import { Settings } from "./pages/Settings.tsx";
import { inviteCode, SignUp } from "./pages/SignUp.tsx";
import { Uploads } from "./pages/Uploads.tsx";
import { useLibrary } from "./stores/library.ts";
import { usePlayer } from "./stores/player.ts";
import { useRadio } from "./stores/radio.ts";
import { useSession } from "./stores/session.ts";
import { useLanguage } from "./i18n.ts";

export function App() {
  // Everything renders from here, so a change of language re-renders (re-translates) it all.
  useLanguage((s) => s.language);
  const status = useSession((s) => s.status);
  const restore = useSession((s) => s.restore);
  const preferences = useSession((s) => s.preferences);

  useEffect(() => {
    void restore();
  }, [restore]);

  useEffect(() => {
    if (status === "signed-in") {
      void usePlayer.getState().loadQueue();
      void useLibrary.getState().loadPlaylists();
      void useLibrary.getState().loadUploads();
    } else if (status === "signed-out") {
      useRadio.getState().leave();
      usePlayer.getState().stop();
    }
  }, [status]);

  useEffect(() => {
    if (preferences) usePlayer.getState().setPreferences(preferences);
  }, [preferences]);

  if (status === "checking") return null;
  if (status !== "signed-in") {
    const code = status === "signed-out" ? inviteCode() : null;
    return code ? <SignUp code={code} /> : <Login />;
  }
  return (
    <BrowserRouter>
      <Routes>
        <Route element={<Shell />}>
          <Route index element={<Home />} />
          <Route path="albums" element={<Albums />} />
          <Route path="artist/:id" element={<Artist />} />
          <Route path="album/:id" element={<Album />} />
          <Route path="queue" element={<Queue />} />
          <Route path="search" element={<Search />} />
          <Route path="playlists" element={<Playlists />} />
          <Route path="playlist/:id" element={<Playlist />} />
          <Route path="settings" element={<Settings />} />
          <Route path="lyrics" element={<Lyrics />} />
          <Route path="history" element={<History />} />
          <Route path="favourites" element={<Favourites />} />
          <Route path="radio" element={<Radio />} />
          <Route path="uploads" element={<Uploads />} />
          <Route path="*" element={<Home />} />
        </Route>
      </Routes>
    </BrowserRouter>
  );
}
