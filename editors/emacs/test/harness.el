;;; harness.el --- L2 conformance driver for the agent-doc Emacs client -*- lexical-binding: t; -*-

;;; Commentary:

;; L2 conformance driver for the Emacs client (`editors/EDITOR-API.md'
;; section 5.1):
;;
;;   emacs --batch -Q -l editors/emacs/test/harness.el
;;
;; It loads the real client package from this checkout into a clean Emacs
;; and answers newline-delimited JSON commands on stdin, one JSON reply per
;; line on stdout (`{"harness":"emacs","ok":...}'), the vocabulary of the
;; Neovim driver (`editors/nvim/test/harness.lua').  The runner
;; (`tests/editor_conformance.rs', `l2_emacs::*') drives it against the
;; real bridge and controller.  Every edit goes through `insert' and
;; `delete-region', every delivery through eglot, and the event loop runs
;; only inside `accept-process-output', as it would between keystrokes.
;;
;; A batch Emacs never reads stdin while it waits for process output, and
;; it buffers what `princ' writes, so the driver reads its stdin and writes
;; its stdout through two `cat' helpers on /proc (Linux).  A batch Emacs
;; never runs idle timers either: the driver runs them once it has been
;; idle for their delay since the last input command, as the command loop
;; would.  That is when eglot sends typing to the bridge.
;;
;; `command' evaluates a Lisp form in the selected window (the Neovim
;; driver runs an Ex command).  A command that expects Emacs to ask (a
;; forced `save', `disk_change' with a `choice') answers the question as
;; the operator would; any other prompt is an error.
;;
;; Offsets are code points of the buffer text (an Emacs buffer holds its
;; final newline), so offset N is position N + 1.

;;; Code:

(require 'cl-lib)
(require 'json)
(require 'subr-x)

(defvar harness--root
  (file-name-directory
   (directory-file-name
    (file-name-directory (or load-file-name buffer-file-name)))))

(defvar harness--messages nil)
(defvar harness--commands-done nil)
(defvar harness--queue-views nil)
(defvar harness--lines nil)
(defvar harness--partial "")
(defvar harness--closed nil)
(defvar harness--out nil)
(defvar harness--in nil)
(defvar harness--client-info nil
  "The `clientInfo' eglot sent in `initialize'.")

(defun harness--log (format-string &rest args)
  (princ (concat "[emacs-harness] " (apply #'format format-string args) "\n")
         #'external-debugging-output))

;; A clean, prompt-free Emacs: a prompt would read the command pipe.
(setq make-backup-files nil
      auto-save-default nil
      create-lockfiles nil
      inhibit-startup-screen t
      eglot-sync-connect 10
      eglot-autoreconnect nil
      use-short-answers t
      ;; `disk_change' runs Auto Revert's own check, not a file watch.
      auto-revert-use-notify nil)
(set-language-environment "UTF-8")
(prefer-coding-system 'utf-8-unix)
(require 'autorevert)

(defvar harness--answers nil
  "What the operator answers the next yes-or-no questions, oldest first.
Each is \"yes\" or \"no\".  A command that expects Emacs to ask binds it;
any other prompt is a harness error.")
(defvar harness--asked nil
  "The questions answered from `harness--answers', oldest first.")

(dolist (prompt '(yes-or-no-p y-or-n-p read-string read-from-minibuffer
                  completing-read read-char-choice ask-user-about-supersession-threat))
  (advice-add prompt :override
              (let ((name prompt))
                (lambda (&rest args)
                  (if (and harness--answers (memq name '(yes-or-no-p y-or-n-p)))
                      (let ((answer (pop harness--answers)))
                        (setq harness--asked (append harness--asked (list (car args))))
                        (equal answer "yes"))
                    (error "The harness never answers a prompt: %s %S" name args))))))

;; No Markdown mode ships with Emacs; a clean Emacs gets a plain stand-in
;; that the client attaches as it would `markdown-mode'.
(unless (fboundp 'markdown-mode)
  (define-derived-mode markdown-mode text-mode "Markdown"
    "Stand-in for markdown-mode in the L2 harness."))
(add-to-list 'auto-mode-alist '("\\.md\\'" . markdown-mode))

(add-to-list 'load-path harness--root)
(require 'agent-doc)

;; Record the `clientInfo' eglot sends, which the bridge registers as the
;; editor version (eglot 1.12, in Emacs 29, sends none).
(cl-defmethod jsonrpc-connection-send :before
  ((_connection agent-doc-eglot-server) &rest args &key method params &allow-other-keys)
  (ignore args)
  (when (memq method '(:initialize initialize))
    (setq harness--client-info (or (plist-get params :clientInfo) :none))))

(add-hook 'agent-doc-command-functions
          (lambda (result) (setq harness--commands-done
                                 (append harness--commands-done (list result)))))
(add-hook 'agent-doc-queue-functions
          (lambda (data) (setq harness--queue-views
                               (append harness--queue-views (list data)))))
(advice-add 'message :around
            (lambda (orig &rest args)
              (let ((text (and (car args) (apply #'format-message args))))
                (when text
                  (setq harness--messages (append harness--messages (list text))))
                (apply orig args))))

(agent-doc-global-mode 1)

;;;; Idle timers and the event loop.

(defvar harness--idle-since (float-time)
  "When the last input command finished: Emacs is idle from then on.")
(defvar harness--idle-fired nil
  "Idle timers already run in the current idle period.")

(defun harness--input ()
  "Start a new idle period, as a keystroke does."
  (setq harness--idle-since (float-time)
        harness--idle-fired nil))

(defun harness--run-idle-timers ()
  (let ((idle (- (float-time) harness--idle-since)))
    (dolist (timer (copy-sequence timer-idle-list))
      (when (and (not (memq timer harness--idle-fired))
                 (<= (float-time (timer--time timer)) idle))
        (push timer harness--idle-fired)
        (condition-case err
            (timer-event-handler timer)
          (error (harness--log "idle timer error: %S" err)))))))

(defun harness--pump (seconds)
  (accept-process-output nil seconds)
  (harness--run-idle-timers))

(defun harness--wait-until (timeout-ms predicate)
  (let ((deadline (+ (float-time) (/ (or timeout-ms 30000) 1000.0)))
        (result nil))
    (while (and (not (setq result (funcall predicate)))
                (< (float-time) deadline))
      (harness--pump 0.02))
    result))

;;;; Buffers, text and offsets.

(defun harness--buffer (path)
  (or (find-buffer-visiting path)
      (error "No buffer for %s" path)))

(defun harness--text (buffer)
  (with-current-buffer buffer
    (save-restriction
      (widen)
      (buffer-substring-no-properties (point-min) (point-max)))))

(defun harness--window (buffer)
  (or (get-buffer-window buffer)
      (error "Buffer %s is not shown in a window" (buffer-name buffer))))

(defun harness--find (buffer needle)
  (let ((index (string-search needle (harness--text buffer))))
    (unless index
      (error "%S is not in %S" needle (harness--text buffer)))
    index))

(defun harness--splice (buffer start stop insert)
  (harness--input)
  (with-current-buffer buffer
    (save-excursion
      (save-restriction
        (widen)
        (unless (= start stop)
          (delete-region (1+ start) (1+ stop)))
        (goto-char (1+ start))
        (insert insert))))
  (list :text (harness--text buffer)))

(defun harness--view ()
  (let* ((window (selected-window))
         (buffer (window-buffer window)))
    (list :shown (vconcat (mapcar (lambda (w)
                                    (or (buffer-file-name (window-buffer w))
                                        (buffer-name (window-buffer w))))
                                  (window-list nil 'no-minibuffer)))
          :window (format "%s" window)
          :windows (length (window-list nil 'no-minibuffer))
          :buffer (or (buffer-file-name buffer) (buffer-name buffer))
          :topline (with-current-buffer buffer
                     (line-number-at-pos (window-start window) t))
          :cursor (vector (with-current-buffer buffer
                            (line-number-at-pos (window-point window) t))
                          (with-current-buffer buffer
                            (save-excursion
                              (goto-char (window-point window))
                              (current-column)))))))

;;;; Commands.

(defvar harness--handlers (make-hash-table :test #'equal))

(defmacro harness-defcommand (name args &rest body)
  (declare (indent 2))
  `(puthash ,name (lambda ,args ,@body) harness--handlers))

(defun harness--arg (command key)
  (let ((value (plist-get command key)))
    (if (eq value :null) nil value)))

;; Open a file in the selected window, as `find-file' does.
(harness-defcommand "open" (command)
  (harness--input)
  (find-file (harness--arg command :path))
  (list :buffer (buffer-name)
        :mode (symbol-name major-mode)
        :text (harness--text (current-buffer))))

(defun harness--attached (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (server (harness--wait-until
                  (harness--arg command :timeout_ms)
                  (lambda ()
                    (let ((server (agent-doc-client buffer)))
                      (and server (eglot--capabilities server) server))))))
    (if (not server)
        (list :attached :false)
      (list :attached t
            :name (jsonrpc-name server)
            :offset_encoding (or (plist-get (eglot--capabilities server)
                                            :positionEncoding)
                                 "utf-16")
            :server_info (or (eglot--server-info server) :null)))))

;; Wait until the bridge client manages the buffer and is initialized.
(harness-defcommand "attached" (command)
  (harness--attached command))

;; Shut the buffer's bridge client down and wait for it to exit, as a
;; client reload (`eglot-reconnect', a package update) does; the buffer
;; stays open.
(harness-defcommand "detach" (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (server (agent-doc-client buffer)))
    (when server
      (eglot-shutdown server))
    (list :stopped (if (harness--wait-until
                        (harness--arg command :timeout_ms)
                        (lambda ()
                          (and (or (null server) (not (jsonrpc-running-p server)))
                               (null (agent-doc-client buffer)))))
                       t :false))))

;; Start the bridge client for the buffer again, as the reloaded client
;; does.
(harness-defcommand "reattach" (command)
  (agent-doc-attach (harness--buffer (harness--arg command :path)))
  (harness--attached command))

(harness-defcommand "text" (command)
  (let ((buffer (harness--buffer (harness--arg command :path))))
    (list :text (harness--text buffer)
          :modified (if (buffer-modified-p buffer) t :false))))

;; Wait until the buffer shows `text'.
(harness-defcommand "wait_text" (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (expected (harness--arg command :text))
         (matched (harness--wait-until (harness--arg command :timeout_ms)
                                       (lambda () (equal (harness--text buffer) expected)))))
    (list :matched (if matched t :false) :text (harness--text buffer))))

;; Type: replace code points `start..end' with `insert'.
(harness-defcommand "edit" (command)
  (harness--splice (harness--buffer (harness--arg command :path))
                   (harness--arg command :start)
                   (harness--arg command :end)
                   (harness--arg command :insert)))

;; Type `insert' before (or, with `after', right after) the first `anchor',
;; located in the buffer as it is now.
(harness-defcommand "type" (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (anchor (harness--arg command :anchor))
         (at (harness--find buffer anchor)))
    (when (eq (harness--arg command :after) t)
      (setq at (+ at (length anchor))))
    (harness--splice buffer at at (harness--arg command :insert))))

;; Delete the first `needle'.
(harness-defcommand "delete" (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (needle (harness--arg command :needle))
         (at (harness--find buffer needle)))
    (harness--splice buffer at (+ at (length needle)) "")))

;; Move the caret of the window showing the buffer to a code-point offset,
;; or (without `offset') read it.  A batch Emacs has no command loop, which
;; runs `post-command-hook' after a keystroke moves the caret, so the
;; driver runs it in the moved window as that loop would.
(harness-defcommand "caret" (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (window (harness--window buffer))
         (offset (harness--arg command :offset)))
    (when offset
      (harness--input)
      (with-selected-window window
        (goto-char (1+ offset))
        (run-hooks 'post-command-hook)))
    (list :offset (1- (window-point window)))))

;; `save-buffer' (with `force', answering yes to Emacs's "changed since
;; visited or saved.  Save anyway?").
(harness-defcommand "save" (command)
  (let ((buffer (harness--buffer (harness--arg command :path)))
        (harness--answers (and (eq (harness--arg command :force) t) (list "yes"))))
    (harness--input)
    (with-current-buffer buffer
      (save-buffer))
    (list :modified (if (buffer-modified-p buffer) t :false))))

;; Another program has rewritten the file: let Emacs notice it.  With
;; `choice', the operator visits the file again (`find-file'), as Vim's
;; `:checktime' rechecks it, and answers Emacs's own question: `""' keeps
;; the buffer (no to "changed on disk.  Discard your edits?"), `"reload"'
;; reads the file.  The reason is `conflict' when Emacs asked about a
;; buffer with unsaved edits, `changed' when it asked to reread an
;; unmodified one.
;; Without `choice', Auto Revert's own check runs (`auto-revert-handler'), as
;; the operator who turns on `global-auto-revert-mode' gets it: an unmodified
;; buffer is reloaded without asking, a modified one is left alone.
(harness-defcommand "disk_change" (command)
  (let* ((path (harness--arg command :path))
         (buffer (harness--buffer path))
         (choice (harness--arg command :choice))
         (unsaved (buffer-modified-p buffer))
         (harness--asked nil))
    (harness--input)
    (if (stringp choice)
        (let ((harness--answers (list (if (equal choice "reload") "yes" "no"))))
          (with-selected-window (harness--window buffer)
            (find-file path)))
      (with-current-buffer buffer
        (auto-revert-handler)))
    (let ((question (car harness--asked)))
      (list :reason (cond ((null question) :null)
                          (unsaved "conflict")
                          (t "changed"))
            :question (or question :null)
            :text (harness--text buffer)
            :modified (if (buffer-modified-p buffer) t :false)))))

;; Evaluate a Lisp form in the selected window (an agent-doc command,
;; `split-window-right', ...).  With `await', wait for that many more
;; `agent-doc-command-functions' calls and return them.
(harness-defcommand "command" (command)
  (let ((before (length harness--commands-done))
        (await (or (harness--arg command :await) 0)))
    (harness--input)
    (with-current-buffer (window-buffer (selected-window))
      (eval (car (read-from-string (harness--arg command :ex))) t))
    (let ((done (harness--wait-until (harness--arg command :timeout_ms)
                                     (lambda ()
                                       (>= (length harness--commands-done)
                                           (+ before await))))))
      (list :done (if done t :false)
            :events (vconcat (mapcar #'harness--command-event
                                     (nthcdr before harness--commands-done)))
            :view (harness--view)))))

(defun harness--command-event (result)
  (list :action (plist-get result :action)
        :argv (vconcat (plist-get result :argv))
        :code (plist-get result :code)
        :stdout (or (plist-get result :stdout) "")
        :stderr (or (plist-get result :stderr) "")
        :timed_out (if (plist-get result :timed-out) t :false)))

(harness-defcommand "view" (_command)
  (list :view (harness--view)))

;; `agent-doc-queue' in the window showing the buffer: wait for the client
;; to show the bridge's view, return the queue buffer's lines and the view,
;; then close its window.
(harness-defcommand "queue_view" (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (window (harness--window buffer))
         (before (length harness--queue-views))
         (width (window-body-width window)))
    (harness--input)
    (with-selected-window window
      (agent-doc-queue))
    (let* ((done (harness--wait-until (harness--arg command :timeout_ms)
                                      (lambda () (> (length harness--queue-views) before))))
           (shown (nth before harness--queue-views)))
      (if (or (not done) (plist-get shown :error))
          (list :shown :false :error (or (plist-get shown :error) "timed out"))
        (let* ((queue (plist-get shown :buffer))
               (lines (split-string (with-current-buffer queue (buffer-string)) "\n"))
               (queue-window (get-buffer-window queue)))
          (when (and queue-window (not (one-window-p)))
            (delete-window queue-window))
          (list :shown t
                :lines (vconcat lines)
                :view (plist-get shown :view)
                :width width))))))

;; Wait until `agent-doc-state' (from `agent-doc/documentState') names
;; `attachment' and, when given, `delivery'.
(harness-defcommand "state" (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (attachment (harness--arg command :attachment))
         (delivery (harness--arg command :delivery))
         (current (lambda () (buffer-local-value 'agent-doc-state buffer)))
         (matched (harness--wait-until
                   (harness--arg command :timeout_ms)
                   (lambda ()
                     (let ((state (funcall current)))
                       (and state
                            (equal (plist-get state :attachment) attachment)
                            (or (null delivery)
                                (equal (plist-get state :delivery) delivery))))))))
    (list :matched (if matched t :false)
          :state (or (funcall current) :null)
          :statusline (agent-doc-mode-line buffer))))

;; Answer an `agent-doc/persistCurrent' the way the client answers the
;; bridge's, for the buffer as it is now, naming `content_hash' and
;; `content_len' (default: the buffer's own); report the outcome and
;; whether the buffer is still modified.
(harness-defcommand "persist" (command)
  (let* ((buffer (harness--buffer (harness--arg command :path)))
         (bytes (encode-coding-string (harness--text buffer) 'utf-8 t))
         (answer (with-current-buffer buffer
                   (agent-doc-persist-current
                    (list :textDocument (list :uri (agent-doc--uri)
                                              :version (agent-doc--version))
                          :expectedContentHash (or (harness--arg command :content_hash)
                                                   (secure-hash 'sha256 bytes))
                          :expectedContentLength (or (harness--arg command :content_len)
                                                     (length bytes)))))))
    (list :answer answer :modified (if (buffer-modified-p buffer) t :false))))

(harness-defcommand "messages" (_command)
  (list :messages (vconcat harness--messages)))

;; Pump the event loop.
(harness-defcommand "wait" (command)
  (let ((deadline (+ (float-time) (/ (or (harness--arg command :ms) 100) 1000.0))))
    (while (< (float-time) deadline)
      (harness--pump 0.02)))
  nil)

(defun harness--servers ()
  (let (servers)
    (maphash (lambda (_project list) (setq servers (append list servers)))
             eglot--servers-by-project)
    servers))

(defun harness--dump-events ()
  (when (getenv "AGENT_DOC_EMACS_LSP_LOG")
    (dolist (server (harness--servers))
      (let ((events (jsonrpc-events-buffer server)))
        (when (buffer-live-p events)
          (dolist (line (split-string (with-current-buffer events (buffer-string)) "\n"))
            (harness--log "lsp: %s" line)))))))

;; Shut every language client down and wait for it to exit.
(harness-defcommand "shutdown" (_command)
  (harness--dump-events)
  (let ((servers (harness--servers)))
    (dolist (server servers)
      (ignore-errors (eglot-shutdown server)))
    (list :stopped (if (harness--wait-until
                        10000 (lambda () (cl-notany #'jsonrpc-running-p servers)))
                       t :false)
          :exit t)))

;;;; The NDJSON loop.

(defun harness--json (value)
  (json-serialize value :null-object :null :false-object :false))

;; jsonrpc reads `null' as nil and `false' as :json-false; written back,
;; they stay null and false.
(defun harness--wire (value)
  (cond ((eq value :json-false) :false)
        ((null value) :null)
        ((and (consp value) (keywordp (car value)))
         (cl-loop for (key item) on value by #'cddr
                  append (list key (harness--wire item))))
        ((consp value) (vconcat (mapcar #'harness--wire value)))
        ((vectorp value) (vconcat (mapcar #'harness--wire value)))
        (t value)))

(defun harness--reply (payload)
  (let ((payload (append (list :harness "emacs") payload)))
    (process-send-string harness--out (concat (harness--json payload) "\n"))))

(defun harness--on-input (_process chunk)
  (let ((pieces (split-string (concat harness--partial chunk) "\n")))
    (setq harness--partial (car (last pieces)))
    (setq harness--lines (append harness--lines (butlast pieces)))))

(defun harness--handle (line)
  (let* ((decoded (condition-case err
                      (cons t (json-parse-string line :object-type 'plist
                                                 :null-object :null
                                                 :false-object :false))
                    (error (cons nil (error-message-string err)))))
         (command (cdr decoded))
         (name (and (car decoded) (plist-get command :command)))
         (handler (and name (gethash name harness--handlers)))
         (result
          (cond ((not (car decoded))
                 (list :ok :false :error (concat "invalid command: " command)))
                ((not handler)
                 (list :ok :false :error (format "unknown command %s" name)))
                (t
                 (condition-case err
                     (let ((value (funcall handler command)))
                       (append (list :ok t) (and value (harness--wire value))))
                   (error
                    (list :ok :false
                          :error (format "%s" (error-message-string err)))))))))
    (when name
      (setq result (append result (list :command name))))
    (harness--reply result)
    (plist-get result :exit)))

(defun harness--main ()
  (setq harness--in
        (make-process :name "harness-stdin" :noquery t :connection-type 'pipe
                      :coding 'utf-8-unix
                      :command (list "cat" (format "/proc/%d/fd/0" (emacs-pid)))
                      :filter #'harness--on-input
                      :sentinel (lambda (process _event)
                                  (unless (process-live-p process)
                                    (setq harness--closed t)))))
  (setq harness--out
        (make-process :name "harness-stdout" :noquery t :connection-type 'pipe
                      :coding 'utf-8-unix
                      :command (list "sh" "-c" (format "exec cat > /proc/%d/fd/1"
                                                       (emacs-pid)))))
  (harness--reply (list :ok t :ready t
                        :version emacs-version
                        :pid (emacs-pid)
                        :plugin_root harness--root))
  (let ((exit nil))
    (while (not exit)
      (harness--pump 0.01)
      (while (and harness--lines (not exit))
        (let ((line (pop harness--lines)))
          (unless (string-empty-p (string-trim line))
            (setq exit (harness--handle line)))))
      (when (and harness--closed (null harness--lines))
        (setq exit t))))
  (process-send-eof harness--out)
  (accept-process-output harness--out 1)
  (kill-emacs 0))

;; The editor version the bridge registers: `clientInfo.version', or
;; "unknown" when eglot sends none.
(harness-defcommand "client_info" (_command)
  (list :client_info (if (memq harness--client-info '(nil :none))
                         :null
                       harness--client-info)))

(harness--main)

;;; harness.el ends here
