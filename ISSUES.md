# Issues

1. **Can't change the model after signing in.** If you sign in with Anthropic, the default model is selected and there is no way to change it.

2. **Typed message doesn't wrap.** When the text in the message box reaches the end of the line, no new line is created. The text keeps being added to the same line, so part of it is out of sight.

3. **Can't scroll up in the chat.** There is no way to scroll to the top of the chat to see earlier messages.

4. **Can't tell if the model is stuck or still working.** While a model is working on something there is no sign of activity, so you can't see whether it is stuck or still going. Add some kind of animation next to the "Message" text in Breacher.

5. **No landing page for a new session.** Starting a new session should show a landing page first, more like opencode.

6. **The working directory isn't shown.** Breacher should show which directory it is currently working in.

7. **"Context too large for the model" on a model with a huge context window.** A model loaded with a 4M-token context still got the error, so the window Breacher trimmed to was not the model's real one (the server's loaded context, capped by the profile, decides it), or the pessimistic token estimate left no room for even the newest exchange. The error should say which window it used and what to change.
