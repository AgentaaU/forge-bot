;;; forge-bot-tests.el --- Tests for the forge-bot Emacs client -*- lexical-binding: t; -*-

(require 'ert)
(require 'forge-bot)

(defun forge-bot-test--respond (client status body &optional keep-alive header)
  (when (process-live-p client)
    (process-send-string
     client (format "HTTP/1.1 %s\r\nContent-Length: %d\r\nConnection: %s\r\n%s\r\n%s"
                    status (string-bytes body) (if keep-alive "keep-alive" "close")
                    (if header (concat header "\r\n") "") body))
    (unless keep-alive
      (process-send-eof client))))

(defun forge-bot-test--reply (client &optional keep-alive)
  (forge-bot-test--respond client "200 OK" "{\"threads\":[],\"models\":[]}" keep-alive))

(defun forge-bot-test--read-request (client bytes handle)
  (let ((request (concat (process-get client 'request) bytes))
        (case-fold-search t))
    (process-put client 'request request)
    (when-let* ((separator (string-search "\r\n\r\n" request)))
      (let* ((headers (substring request 0 separator))
             (body-size (if (string-match "\r\nContent-Length: \\([0-9]+\\)" headers)
                            (string-to-number (match-string 1 headers))
                          0))
             (request-size (+ separator 4 body-size)))
        (when (>= (length request) request-size)
          (process-put client 'request (substring request request-size))
          (funcall handle client headers))))))

(defun forge-bot-test--with-http-server (handle check)
  (let* ((clients nil)
         (server
          (make-network-process
           :name "forge-bot-test-server" :host "127.0.0.1" :service t
           :family 'ipv4 :server t :noquery t :coding 'binary
           :log
           (lambda (_server client _message)
             (push client clients)
             (set-process-query-on-exit-flag client nil)
             (set-process-filter client
                                 (lambda (process bytes)
                                   (forge-bot-test--read-request process bytes handle))))))
         (forge-bot-url (format "http://127.0.0.1:%d" (process-contact server :service)))
         (forge-bot-auto-refresh nil)
         (forge-bot-request-timeout 0.5)
         (url-proxy-services nil)
         (auth-sources nil))
    (unwind-protect
        (funcall check)
      (dolist (client clients) (delete-process client))
      (delete-process server))))

(defun forge-bot-test--with-delayed-response (check)
  (let ((timer nil)
        (requests 0))
    (unwind-protect
        (forge-bot-test--with-http-server
         (lambda (client _request)
           (if (= (cl-incf requests) 1)
               (setq timer (run-at-time 3 nil #'forge-bot-test--reply client))
             (forge-bot-test--reply client)))
         (lambda ()
           (funcall check)
           (should (= requests 2))))
      (when timer (cancel-timer timer)))))

(defun forge-bot-test--wait-for-refresh ()
  (let ((deadline (+ (float-time) 3)))
    (while (and forge-bot--request-buffer (< (float-time) deadline))
      (accept-process-output nil 0.05))
    (should-not forge-bot--request-buffer)
    (should-not forge-bot--request-timer)))

(ert-deftest forge-bot-role-displays-server-templates-and-human-description ()
  (dolist (map (list forge-bot-table-mode-map forge-bot-page-mode-map))
    (should (eq (lookup-key map (kbd "r")) #'forge-bot-role)))
  (forge-bot-test--with-http-server
   (lambda (client request)
     (should (string-prefix-p "GET /role.json " request))
     (forge-bot-test--respond
      client "200 OK"
      (json-serialize
       '((roles . [((name . "Default") (description . "Issue comment")
                    (prompt . "Work for @{caller}\n{message}") (follow_up . "Continue work"))
                   ((name . "Reviewer") (description . "Pull request")
                    (prompt . "Review <diff>") (follow_up . "Continue review"))
                   ((name . "Human") (description . "No prompt template."))])))))
   (lambda ()
     (save-window-excursion
       (forge-bot-role)
       (unwind-protect
           (progn
             (forge-bot-test--wait-for-refresh)
             (should (derived-mode-p 'forge-bot-page-mode))
             (should buffer-read-only)
             (should-not forge-bot--timer)
             (goto-char (point-min))
             (dolist (text '("Default" "Issue comment" "Work for @{caller}\n{message}"
                             "Continue work" "Reviewer" "Pull request" "Review <diff>"
                             "Continue review" "Human" "No prompt template."))
               (should (search-forward text nil t)))
             (should (string-empty-p (string-trim (buffer-substring (point) (point-max))))))
         (kill-buffer (current-buffer)))))))

(ert-deftest forge-bot-missing-json-views-link-to-the-browser-dashboard ()
  (dolist (view '(("/admin/snapshot" "/admin" forge-bot-admin)
                  ("/role.json" "/role" forge-bot-role)
                  ("/statistics.json" "/statistics" forge-bot-statistics)
                  ("/status/details.json?key=owner%2Frepo" "/status/details?key=owner%2Frepo"
                   forge-bot--open-view details "owner/repo")))
    (pcase-let ((`(,endpoint ,browser-path ,command . ,arguments) view))
      (forge-bot-test--with-http-server
       (lambda (client request)
         (should (string-prefix-p (concat "GET " endpoint " ") request))
         (forge-bot-test--respond client "404 Not Found" ""))
       (lambda ()
         (save-window-excursion
           (apply command arguments)
           (unwind-protect
               (progn
                 (forge-bot-test--wait-for-refresh)
                 (should (string-match-p "Upgrade the forge-bot server" (buffer-string)))
                 (let ((button (next-button (point-min)))
                       opened)
                   (should button)
                   (cl-letf (((symbol-function 'browse-url)
                              (lambda (url) (setq opened url))))
                     (button-activate button))
                   (should (equal opened (concat forge-bot-url browser-path)))))
             (kill-buffer (current-buffer)))))))))

(ert-deftest forge-bot-details-keeps-thread-not-found-error ()
  (forge-bot-test--with-http-server
   (lambda (client _request)
     (forge-bot-test--respond client "404 Not Found" "thread not found"))
   (lambda ()
     (with-temp-buffer
       (forge-bot-page-mode)
       (setq forge-bot--server forge-bot-url forge-bot--view 'details
             forge-bot--argument "missing")
       (forge-bot-refresh)
       (forge-bot-test--wait-for-refresh)
       (should (equal header-line-format '(" forge-bot HTTP 404 thread not found")))
       (should-not (next-button (point-min)))))))

(ert-deftest forge-bot-admin-sends-only-a-configured-operator-token ()
  (let ((forge-bot--server "http://127.0.0.1:8080"))
    (dolist (case '((nil nil) ("" nil) ("test-token" "Bearer test-token")))
      (pcase-let ((`(,token ,expected) case))
        (cl-letf (((symbol-function 'auth-source-search)
                   (lambda (&rest _) (list (list :secret token))))
                  ((symbol-function 'forge-bot--await-response)
                   (lambda (_url _admin)
                     (should (equal expected
                                    (cdr (assoc "Authorization" url-request-extra-headers)))))))
          (forge-bot--request "/admin/snapshot"))))))

(ert-deftest forge-bot-admin-shows-token-guidance-without-prompting ()
  (let ((requests 0))
    (forge-bot-test--with-http-server
     (lambda (client request)
       (cl-incf requests)
       (should (string-prefix-p "GET /admin/snapshot " request))
       (forge-bot-test--respond client "401 Unauthorized" "" nil
                                "WWW-Authenticate: Basic realm=\"forge-bot admin\", charset=\"UTF-8\""))
     (lambda ()
       (save-window-excursion
         (cl-letf (((symbol-function 'read-string)
                    (lambda (&rest _) (ert-fail "HTTP authentication prompted for a username")))
                   ((symbol-function 'read-passwd)
                    (lambda (&rest _) (ert-fail "HTTP authentication prompted for a password"))))
           (forge-bot-admin)
           (unwind-protect
               (progn
                 (forge-bot-test--wait-for-refresh)
                 (should (equal header-line-format
                                '(" HTTP 401 from forge-bot. Check the operator token in auth-source")))
                 (should (= requests 1)))
             (kill-buffer (current-buffer)))))))))

(ert-deftest forge-bot-refresh-timeout-releases-request-and-allows-retry ()
  (forge-bot-test--with-delayed-response
   (lambda ()
     (with-temp-buffer
       (forge-bot-table-mode)
       (setq forge-bot--server forge-bot-url forge-bot--view 'status)
       (forge-bot-refresh)
       (let* ((request forge-bot--request-buffer)
              (process (get-buffer-process request)))
         (should (process-live-p process))
         (cl-letf (((symbol-function 'yes-or-no-p)
                    (lambda (&rest _) (ert-fail "Request cleanup prompted"))))
           (forge-bot-test--wait-for-refresh))
         (should-not (buffer-live-p request))
         (should-not (process-live-p process))
         (should (string-match-p "Timed out" (car header-line-format))))
       (let ((forge-bot-request-timeout 2))
         (forge-bot-refresh)
         (forge-bot-test--wait-for-refresh))
       (should (string-match-p "No threads yet" (buffer-string)))))))

(ert-deftest forge-bot-catalog-timeout-releases-request-and-allows-retry ()
  (forge-bot-test--with-delayed-response
   (lambda ()
     (let ((forge-bot--server forge-bot-url)
           (retrieve (symbol-function 'url-retrieve))
           request process)
       (cl-letf (((symbol-function 'url-retrieve)
                  (lambda (&rest args)
                    (setq request (apply retrieve args)
                          process (get-buffer-process request))
                    (should (process-live-p process))
                    request))
                 ((symbol-function 'yes-or-no-p)
                  (lambda (&rest _) (ert-fail "Request cleanup prompted"))))
         (let ((error (should-error (forge-bot--request "/admin/agent-models" '((user . "test"))))))
           (should (string-match-p "Timed out" (error-message-string error))))
         (should-not (buffer-live-p request))
         (should-not (process-live-p process))
         (let ((forge-bot-request-timeout 2))
           (should (assq 'models (forge-bot--request "/admin/agent-models" '((user . "test")))))))))))

(ert-deftest forge-bot-catalog-timeout-does-not-resend-on-a-keep-alive-connection ()
  (let ((status-clients nil)
        (posts nil)
        (reply-timer nil))
    (unwind-protect
        (forge-bot-test--with-http-server
         (lambda (client request)
           (cond
            ((string-prefix-p "GET /status.json " request)
             (push client status-clients)
             (forge-bot-test--reply client t))
            ((string-prefix-p "POST /admin/agent-models " request)
             (push client posts)
             (if (= (length posts) 1)
                 (setq reply-timer (run-at-time 5 nil #'forge-bot-test--reply client t))
               (forge-bot-test--reply client t)))))
         (lambda ()
           (let ((forge-bot--server forge-bot-url)
                 (url-http-attempt-keepalives t)
                 (url-http-version "1.1")
                 (finished 0)
                 (payload '((user . "test")))
                 (retrieve (symbol-function 'url-retrieve))
                 (prompts 0)
                 request process)
             ;; Both requests must be in flight before Emacs pools either connection.
             (dotimes (_ 2)
               (forge-bot--request "/status.json" nil
                                   (lambda (_status)
                                     (should (assq 'threads (forge-bot--response)))
                                     (forge-bot--dispose-request (current-buffer))
                                     (cl-incf finished))))
             (let ((deadline (+ (float-time) 3)))
               (while (and (< finished 2) (< (float-time) deadline))
                 (accept-process-output nil 0.05)))
             (should (= finished 2))
             (should (= (length status-clients) 2))
             (should-not (eq (car status-clients) (cadr status-clients)))

             (cl-letf (((symbol-function 'url-retrieve)
                        (lambda (&rest args)
                          (setq request (apply retrieve args)
                                process (get-buffer-process request))
                          request))
                       ((symbol-function 'yes-or-no-p)
                        (lambda (&rest _)
                          (cl-incf prompts)
                          nil)))
               (let ((error (should-error (forge-bot--request "/admin/agent-models" payload))))
                 (should (string-match-p "Timed out" (error-message-string error))))
               ;; Give the server a chance to receive an unexpected resend.
               (let ((deadline (+ (float-time) 0.1)))
                 (while (and (< (length posts) 2) (< (float-time) deadline))
                   (accept-process-output nil 0.02)))
               (should (= (length posts) 1))
               (should (memq (car posts) status-clients))
               (should (zerop prompts))
               (should-not (buffer-live-p request))
               (should-not (process-live-p process)))

             (let ((forge-bot-request-timeout 2))
               (should (assq 'models (forge-bot--request "/admin/agent-models" payload))))
             (should (= (length posts) 2)))))
      (when reply-timer (cancel-timer reply-timer)))))

(ert-deftest forge-bot-configured-and-explicit-models-filter-effort-equally ()
  (dolist (case '((nil "Default (codex)" "Default (configured)" "")
                  (nil "Default (codex)" "configured" "configured")
                  ("other" "codex" "Default (configured)" "")))
    (pcase-let ((`(,current-agent ,adapter-choice ,model-choice ,expected-override) case))
      (let ((forge-bot--argument "")
            (saved nil))
        (cl-letf (((symbol-function 'completing-read)
                   (lambda (prompt options &rest _)
                     (pcase prompt
                       ("Adapter: " adapter-choice)
                       ("Model ID: "
                        (should (member "Default (configured)" options))
                        (should (member forge-bot--custom-model options))
                        model-choice)
                       ("Reasoning effort: "
                        (should (equal options '("Agent default" "low" "high")))
                        "high"))))
                  ((symbol-function 'forge-bot--request)
                   (lambda (path &rest _)
                     (should (equal path "/admin/agent-models"))
                     '((models "configured") (reasoning_efforts (configured "low" "high")))))
                  ((symbol-function 'yes-or-no-p) (lambda (_) t))
                  ((symbol-function 'forge-bot--admin-action)
                   (lambda (path payload _)
                     (should (equal path "agent-settings"))
                     (setq saved payload))))
          (forge-bot--edit-settings
           `((id . "test") (agent . ,current-agent) (default_agent . "codex")
             (configured_agent . "codex") (configured_model . "configured"))
           '(((name . "codex") (effort_levels "low" "medium" "high" "ultra"))
             ((name . "other"))))
          (should (equal (alist-get 'model saved) expected-override))
          (should (equal (alist-get 'effort saved) "high")))))))

(ert-deftest forge-bot-effort-edits-preserve-fast-mode-only-for-unchanged-supported-agents ()
  (dolist (repository '("" "owner/repo"))
    (let ((forge-bot--argument repository)
          (agents '(((name . "codex") (effort_levels "low" "high"))
                    ((name . "pi-rpc") (effort_levels "low" "high"))
                    ((name . "claude") (effort_levels "low" "high"))))
          adapter saved)
      (cl-letf (((symbol-function 'forge-bot--choice)
                 (lambda (prompt &rest _)
                   (pcase prompt
                     ("Adapter: " adapter)
                     ("Model ID: " "")
                     ("Reasoning effort: " "high"))))
                ((symbol-function 'forge-bot--request) (lambda (&rest _) nil))
                ((symbol-function 'yes-or-no-p) (lambda (_) t))
                ((symbol-function 'forge-bot--admin-action)
                 (lambda (path payload _)
                   (should (equal path "agent-settings"))
                   (setq saved (json-parse-string (json-serialize payload) :object-type 'alist)))))
        (dolist (case '((nil "" t t)
                        ("codex" "codex" t t)
                        ("codex" "" t t)
                        (nil "codex" :false :false)
                        ("pi-rpc" "pi-rpc" t t)
                        ("codex" "pi-rpc" t nil)
                        ("pi-rpc" "" t nil)
                        ("codex" "claude" t nil)
                        ("claude" "codex" t nil)
                        ("claude" "claude" :false nil)))
          (pcase-let ((`(,current ,choice ,fast ,expected) case))
            (setq adapter choice)
            (forge-bot--edit-settings
             `((id . "test") (agent . ,current) (default_agent . "codex")
               (effort . "low") (fast_mode . ,fast)) agents)
            (should (equal (alist-get 'repository saved) repository))
            (should (equal (alist-get 'effort saved) "high"))
            (should (eq (alist-get 'fast_mode saved) expected))))
        (forge-bot--reset-settings "test")
        (should (eq (alist-get 'reset saved) t))
        (should-not (assq 'fast_mode saved))))))

(ert-deftest forge-bot-model-picker-offers-a-custom-id-without-a-catalog ()
  (let ((forge-bot--argument "")
        (model-options nil)
        (saved nil))
    (cl-letf (((symbol-function 'completing-read)
               (lambda (prompt options &rest _)
                 (pcase prompt
                   ("Adapter: " "claude")
                   ("Model ID: "
                    (setq model-options options)
                    forge-bot--custom-model)
                   (_ (ert-fail (format "Unexpected prompt %s" prompt))))))
              ((symbol-function 'read-string)
               (lambda (prompt &rest _)
                 (should (equal prompt
                                "Enter the model ID accepted by this agent: "))
                 "claude-opus-5-5"))
              ((symbol-function 'forge-bot--request)
               (lambda (path &rest _)
                 (should (equal path "/admin/agent-models"))
                 '((models) (supported . :false))))
              ((symbol-function 'yes-or-no-p) (lambda (_) t))
              ((symbol-function 'forge-bot--admin-action)
               (lambda (path payload _)
                 (should (equal path "agent-settings"))
                 (setq saved payload))))
      (forge-bot--edit-settings
       '((id . "test") (agent . "claude") (default_agent . "claude")
         (configured_agent . "claude") (configured_model)
         (model) (models) (effort))
       '(((name . "claude")))))
    (should (member forge-bot--custom-model model-options))
    (should (equal (alist-get 'agent saved) "claude"))
    (should (equal (alist-get 'model saved) "claude-opus-5-5"))))

(defun forge-bot-test--render-status ()
  (forge-bot-table-mode)
  (setq forge-bot--view 'status
        forge-bot--snapshot
        '((threads ((state . "running") (repository . "thread-name")
                    (worker . "worker-name")))))
  (forge-bot--render))

(ert-deftest forge-bot-status-context-is-independent-of-cache ()
  (with-temp-buffer
    (forge-bot-table-mode)
    (setq forge-bot--view 'status)
    (dolist (case '((((context_percent . 25.125)) "25.1%")
                    (((context_percent . 0)) "0.0%")
                    (((context_percent)) "—")
                    (nil "—")))
      (setq forge-bot--snapshot
            `((threads ((key . "a") (state . "running") (repository . "one")
                        (cache (prompt_tokens . 1000) (cached_tokens . 750))
                        ,@(car case) (queued . 2)))))
      (forge-bot--render)
      (should (equal (car (aref tabulated-list-format 7)) "Context"))
      (let ((row (tabulated-list-get-entry)))
        (should (equal (aref row 6) "75.0%"))
        (should (equal (aref row 7) (cadr case)))
        (should (equal (aref row 8) "2"))))))

(ert-deftest forge-bot-status-styles-survive-refresh-and-keep-selection ()
  (save-window-excursion
    (with-temp-buffer
      (set-window-buffer nil (current-buffer))
      (forge-bot-table-mode)
      (let ((first '((key . "a") (location . "https://forge/a") (state . "running")
                     (repository . "one") (last_success . :false)))
            (second '((key . "b") (state . "queued") (repository . "two"))))
        (setq forge-bot--view 'status
              forge-bot--snapshot `((threads ,first ,second ((key . "c") (state . "zombie")))))
        (forge-bot--render)
        (should (string-match-p "1 running · 1 queued · 1 zombie · 0 idle" forge-bot--view-line))
        (goto-char (point-min))
        (should (eq (get-text-property (point) 'face) 'forge-bot-running))
        (search-forward "Failed")
        (should (eq (get-text-property (1- (point)) 'face) 'error))
        (forward-line 1)
        (should (eq (get-text-property (point) 'face) 'forge-bot-queued))
        (save-excursion
          (forward-line 1)
          (should (eq (get-text-property (point) 'face) 'forge-bot-zombie)))
        ;; Refresh first with unchanged data, then with the selected row
        ;; moved.  No post-command hook runs between rendering and checking.
        (hl-line-highlight)
        (dolist (snapshot (list forge-bot--snapshot `((threads ,second))))
          (setq forge-bot--snapshot snapshot)
          (forge-bot--render)
          (should (equal (car (tabulated-list-get-id)) "b"))
          (should (= (overlay-start hl-line-overlay) (line-beginning-position)))
          (should (= (overlay-end hl-line-overlay) (line-beginning-position 2))))
        (should (string-match-p "0 running · 1 queued · 0 zombie · 0 idle" forge-bot--view-line))))))

(ert-deftest forge-bot-background-refresh-respects-nonsticky-highlighting ()
  (save-window-excursion
    (let ((hl-line-sticky-flag nil)
          (hl-line-overlay-buffer nil))
      (with-temp-buffer
        (forge-bot-test--render-status)
        (let ((background (current-buffer)))
          (with-temp-buffer
            (set-window-buffer nil (current-buffer))
            (forge-bot-test--render-status)
            (with-current-buffer background
              (forge-bot--render)
              (should-not hl-line-overlay))
            (should (eq (overlay-buffer hl-line-overlay) (current-buffer)))
            (should (eq (overlay-get hl-line-overlay 'window) (selected-window)))
            (hl-line-mode -1)
            (forge-bot--render)
            (should-not hl-line-overlay)))))))

(ert-deftest forge-bot-statistics-respects-an-existing-tab-line ()
  (with-temp-buffer
    (forge-bot-table-mode)
    (setq-local tab-line-format '("Existing tabs"))
    (setq forge-bot--view 'statistics
          forge-bot--argument "models"
          forge-bot--snapshot '((models ("sample" ((runs . 2) (reported_runs . 1)
                                                  (prompt_tokens . 100) (cached_tokens . 75))))))
    (forge-bot--render)
    (should (equal tab-line-format '("Existing tabs")))
    (should (equal (tabulated-list-get-id) '("sample")))
    (should (equal (aref (tabulated-list-get-entry) 5) "75.0%"))
    (should (plist-get (nthcdr 3 (aref tabulated-list-format 3)) :right-align))))

(ert-deftest forge-bot-run-history-keeps-output-and-button-navigation ()
  (with-temp-buffer
    (forge-bot-page-mode)
    (setq forge-bot--view 'details
          forge-bot--snapshot
          '((thread (repository . "one") (number . 3) (state . "running"))
            (runs ((agent . "test") (message . "first\n  second")))
            (live_output . "line 1\n  line 2")))
    (forge-bot--render)
    (should (eq (get-text-property (point-min) 'face) 'forge-bot-title))
    (call-interactively (key-binding (kbd "TAB")))
    (should (equal (button-label (button-at (point))) "Open forge thread"))
    (should (search-forward "Request\nfirst\n  second" nil t))
    (should (search-forward "Live output\nline 1\n  line 2" nil t))))

(ert-deftest forge-bot-table-header-clips-titles ()
  (save-window-excursion
    (with-temp-buffer
      (forge-bot-test--render-status)
      (set-window-buffer nil (current-buffer))
      ;; Exercise the native header format for this Emacs release.
      (let ((source forge-bot--header-source)
            (tail " Agent Model Effort Cache hit Context Queued Runs Updated Last result"))
        (dolist (case '((10 . "Thread Worker")
                        (13 . "ead Worker")
                        (47 . "Worker")))
          (set-window-hscroll nil (car case))
          (let* ((header (forge-bot--header-line))
                 (titles (if (stringp header) header (nth 2 header))))
            (should (equal (string-join (split-string titles) " ")
                           (concat (cdr case) tail)))))
        (set-window-hscroll nil 0)
        (should (eq (forge-bot--header-line) source))))))

(defun forge-bot-test--screen-text (window column width &optional body)
  "Read WIDTH displayed characters from COLUMN in WINDOW's header or BODY."
  (let* ((frame (window-frame window))
         (cell (frame-char-width frame))
         (y (+ (/ (frame-char-height frame) 2)
               (window-tab-line-height window)
               (if body (window-header-line-height window) 0))))
    (apply #'string
           (cl-loop for col from column below (+ column width)
                    for pos = (posn-at-x-y (+ (* col cell) (/ cell 4)) y window)
                    collect
                    (if body
                        (char-after (posn-point pos))
                      (pcase (posn-string pos)
                        (`(,string . ,index) (aref string index))
                        (_ ?\s)))))))

(defun forge-bot-test--check-rendered-column (window column heading value)
  (should (equal (forge-bot-test--screen-text window column (length heading))
                 heading))
  (should (equal (forge-bot-test--screen-text window column (length value) t)
                 value)))

(ert-deftest forge-bot-table-header-tracks-horizontal-scroll ()
  (skip-unless (display-graphic-p))
  (save-window-excursion
    (delete-other-windows)
    (with-temp-buffer
      (forge-bot-test--render-status)
      (set-window-buffer nil (current-buffer))
      (dolist (case '((10 0 "Thread" "thread-name")
                      (13 0 "ead" "ead-name")
                      (13 34 "Worker" "worker-name")
                      (47 0 "Worker" "worker-name")
                      (0 0 "State" "running")
                      (0 10 "Thread" "thread-name")))
        (pcase-let ((`(,scroll ,column ,heading ,value) case))
          (set-window-hscroll nil scroll)
          (redisplay t)
          (forge-bot-test--check-rendered-column (selected-window) column heading value))))))

(ert-deftest forge-bot-table-header-is-derived-per-window ()
  (skip-unless (display-graphic-p))
  (save-window-excursion
    (delete-other-windows)
    (with-temp-buffer
      (forge-bot-test--render-status)
      (let* ((top (selected-window))
             (bottom (split-window-below))
             (source forge-bot--header-source)
             (titles (if (stringp source) source (nth 2 source)))
             (original (copy-sequence titles)))
        (set-window-buffer top (current-buffer))
        (set-window-buffer bottom (current-buffer))
        (set-window-hscroll top 3)
        (set-window-hscroll bottom 0)
        (dolist (selected (list top bottom))
          (with-selected-window selected
            (force-mode-line-update t)
            (redisplay t)
            (forge-bot-test--check-rendered-column top 0 "te" "ning")
            (forge-bot-test--check-rendered-column top 7 "Thread" "thread-name")
            (forge-bot-test--check-rendered-column bottom 0 "State" "running")
            (forge-bot-test--check-rendered-column bottom 10 "Thread" "thread-name")))
        (should (eq source forge-bot--header-source))
        (should (equal-including-properties titles original))
        ;; Sorting rebuilds the header, including the indicator and buttons.
        (with-selected-window top
          (tabulated-list-sort 1)
          (set-window-hscroll top 3)
          (redisplay t)
          (forge-bot-test--check-rendered-column top 7 "Thread" "thread-name")
          (forge-bot-test--check-rendered-column bottom 10 "Thread" "thread-name"))))))

(ert-deftest forge-bot-post-completes-from-public-summary ()
  (forge-bot-test--with-http-server
   (lambda (client request)
     (should (string-prefix-p "GET / " request))
     (should-not (string-match-p "Authorization:" request))
     (forge-bot-test--respond
      client "200 OK"
      "{\"mentions\":[\"@builder\",\"@review-bot\"],\"mention\":\"@legacy\",
        \"agents\":[\"codex\",\"pi-rpc\"],\"effort_levels\":[\"high\",\"low\"]}"))
   (lambda ()
     (with-temp-buffer
       (let ((forge-bot-mention-models '("vendor/model")))
         (forge-bot--setup-post)
         (insert "Please ")
         (forge-bot-test--wait-for-refresh)
         (should (equal (buffer-string) "Please "))
         (let ((last-command-event ?@) hint)
           (cl-letf (((symbol-function 'message)
                      (lambda (fmt &rest args) (setq hint (apply #'format fmt args)))))
             (self-insert-command 1))
           (should (equal hint "@builder  @review-bot")))
         (insert "rev")
         (completion-at-point)
         (should (equal (buffer-string) "Please @review-bot"))
         (dolist (prefix '(" --agent=c" " --model=v" " --effort=h"))
           (insert prefix)
           (completion-at-point))
         (should (equal (buffer-string)
                        "Please @review-bot --agent=codex --model=vendor/model --effort=high"))
         (insert " --")
         (should-not (forge-bot-completion-at-point)))))))

(ert-deftest forge-bot-post-completes-reported-models-by-agent ()
  (forge-bot-test--with-http-server
   (lambda (client request)
     (should-not (string-match-p "Authorization:" request))
     (forge-bot-test--respond
      client "200 OK"
      "{\"mentions\":[\"@bot\"],\"agents\":[\"one\",\"two\"],
        \"models_by_agent\":{\"one\":[\"vendor/model.v2\"],\"two\":[\"other\"]}}"))
   (lambda ()
     (with-temp-buffer
       (forge-bot--setup-post)
       (forge-bot-test--wait-for-refresh)
       (insert "@bot --model=")
       (should (equal (all-completions "--model=" (nth 2 (forge-bot-completion-at-point)))
                      '("--model=vendor/model.v2" "--model=other")))
       (insert "vendor/")
       (completion-at-point)
       (should (equal (buffer-string) "@bot --model=vendor/model.v2"))
       (erase-buffer)
       (insert "@bot --agent=two --m")
       (completion-at-point)
       (should (equal (buffer-string) "@bot --agent=two --model="))
       (should (equal (all-completions "--model=" (nth 2 (forge-bot-completion-at-point)))
                      '("--model=other")))
       (let ((forge-bot-mention-models '("local" "other")))
         (should (equal (all-completions "--model=" (nth 2 (forge-bot-completion-at-point)))
                        '("--model=local" "--model=other"))))))))

(ert-deftest forge-bot-post-does-not-answer-authentication-challenges ()
  (let (requests prompts)
    (forge-bot-test--with-http-server
     (lambda (client headers)
       (push headers requests)
       (if (cdr requests)
           (forge-bot-test--respond client "200 OK" "{\"mention\":\"@unexpected\"}")
         (forge-bot-test--respond client "401 Unauthorized" "" nil
                                  "WWW-Authenticate: Basic realm=\"private\"")))
     (lambda ()
       (with-temp-buffer
         (cl-letf (((symbol-function 'auth-source-search)
                    (lambda (&rest args)
                      (when (equal (plist-get args :user) "operator")
                        '((:secret "dummy-operator-token")))))
                   ((symbol-function 'read-string)
                    (lambda (&rest _) (push 'username prompts) "dummy"))
                   ((symbol-function 'read-passwd)
                    (lambda (&rest _) (push 'password prompts) "dummy")))
           (forge-bot--setup-post)
           (forge-bot-test--wait-for-refresh)
           (should-not prompts)
           (should (= 1 (length requests)))
           (should (string-match-p "^Host:" (car requests)))
           (should-not (string-match-p "^Authorization:" (car requests)))
           (insert "@")
           (should-not (forge-bot-completion-at-point))))))))

(ert-deftest forge-bot-post-ignores-incompatible-summaries ()
  (dolist (body '("{\"mentions\":42}" "42" "[\"@bot\"]" "{\"mention\":true}"
                  "{\"mentions\":[\"@bot\",null]}"
                  "{\"mentions\":[\"@bot\"],\"agents\":\"codex\"}"
                  "{\"mention\":\"@bot\",\"effort_levels\":[1]}"))
    (forge-bot-test--with-http-server
     (lambda (client _headers)
       (forge-bot-test--respond client "200 OK" body))
     (lambda ()
       (with-temp-buffer
         (forge-bot--setup-post)
         (forge-bot-test--wait-for-refresh)
         (let ((last-command-event ?@))
           (self-insert-command 1))
         (should (equal (buffer-string) "@"))
         (should-not (forge-bot-completion-at-point))
         (insert "bot --")
         (should-not (forge-bot-completion-at-point)))))))

(ert-deftest forge-bot-post-accepts-legacy-summary ()
  (forge-bot-test--with-http-server
   (lambda (client _headers)
     (forge-bot-test--respond client "200 OK" "{\"mention\":\"@bot\",\"agents\":[\"codex\"]}"))
   (lambda ()
     (with-temp-buffer
       (forge-bot--setup-post)
       (forge-bot-test--wait-for-refresh)
       (insert "@b")
       (completion-at-point)
       (insert " --agent=c")
       (completion-at-point)
       (should (equal (buffer-string) "@bot --agent=codex"))))))

(ert-deftest forge-bot-post-respects-mention-and-option-boundaries ()
  (with-temp-buffer
    (setq forge-bot--snapshot '((mention . "@bot") (agents "codex") (effort_levels "high")))
    (dolist (text '("name@bot" "name@bot --" "@bot-other --" "@human --"
                    "@bot fix --" "@bot\n--" "@bot --unknown=yes --"
                    "@bot --agent= --" "@bot --effort=bad --"))
      (erase-buffer)
      (insert text)
      (should-not (forge-bot-completion-at-point)))
    (erase-buffer)
    (insert "(@BOT\t--model=custom/one --")
    (let ((data (forge-bot-completion-at-point)))
      (should (equal (nth 2 data) '("--agent=codex" "--effort=high")))
      (should (eq 'no (plist-get (nthcdr 3 data) :exclusive))))))

(ert-deftest forge-bot-post-tolerates-unavailable-dashboard ()
  (forge-bot-test--with-http-server
   (lambda (client _request)
     (forge-bot-test--respond client "503 Service Unavailable" "offline"))
   (lambda ()
     (with-temp-buffer
       (forge-bot--setup-post)
       (insert "@")
       (forge-bot-test--wait-for-refresh)
       (should-not (forge-bot-completion-at-point))
       (should-not header-line-format)
       (should (equal (buffer-string) "@"))))))

(ert-deftest forge-bot-admin-cancels-the-displayed-queue ()
  (with-temp-buffer
    (forge-bot--admin-page '((repository . "") (capacity . "Busy")
                             (threads . (((key . "task") (repository . "o/r")
                                          (agent . "custom") (state . "queued") (queued . 2))))))
    (goto-char (point-min))
    (search-forward "Queued (2)")
    (search-forward "Cancel queue")
    (let (saved)
      (cl-letf (((symbol-function 'yes-or-no-p) (lambda (_) t))
                ((symbol-function 'forge-bot--admin-action)
                 (lambda (path payload _message)
                   (should (equal path "terminate-thread"))
                   (setq saved payload))))
        (button-activate (button-at (1- (point))))
        (should (equal saved '((key . "task") (state . "queued"))))))))

(ert-deftest forge-bot-create-user-shows-missing-setup-before-prompting ()
  (with-temp-buffer
    (forge-bot--admin-page '((repository . "") (capacity . "Idle")
                             (provisioning . :false)
                             (provisioning_error . "Set FORGE_BOT_FORGEJO_ADMIN_TOKEN")))
    (goto-char (point-min))
    (search-forward "Create agent user")
    (cl-letf (((symbol-function 'read-string)
               (lambda (&rest _) (ert-fail "Unexpected account prompt"))))
      (let ((err (should-error (button-activate (button-at (1- (point))))
                               :type 'user-error)))
        (should (equal (error-message-string err) "Set FORGE_BOT_FORGEJO_ADMIN_TOKEN"))))))

(ert-deftest forge-bot-create-user-requires-confirmation ()
  (dolist (confirm '(nil t))
    (let ((answers '("new-bot" "new@example.org" "worker"))
          saved)
      (cl-letf (((symbol-function 'read-string)
                 (lambda (&rest _) (pop answers)))
                ((symbol-function 'yes-or-no-p) (lambda (_) confirm))
                ((symbol-function 'forge-bot--request)
                 (lambda (path payload)
                   (should (equal path "/admin/users"))
                   (setq saved payload)
                   '((config . "[users.new-bot]\ntoken = \"secret\"")))))
        (save-window-excursion
          (forge-bot--create-user)
          (when confirm
            (should buffer-read-only)
            (should (string-suffix-p "[users.new-bot]\ntoken = \"secret\"" (buffer-string)))
            (let ((buffer (current-buffer)))
              (call-interactively (key-binding (kbd "q")))
              (should-not (buffer-live-p buffer)))))
        (should (equal saved
                       (and confirm '((login . "new-bot")
                                      (email . "new@example.org")
                                      (host_user . "worker")))))))))

(ert-deftest forge-bot-create-user-without-linux-account ()
  (let ((answers '("new-bot" "" "")))
    (cl-letf (((symbol-function 'read-string)
               (lambda (&rest _) (pop answers)))
              ((symbol-function 'yes-or-no-p)
               (lambda (prompt)
                 (should (equal prompt "Create Forgejo user new-bot only? "))))
              ((symbol-function 'forge-bot--request)
               (lambda (_path payload)
                 (should (equal (alist-get 'host_user payload) ""))
                 '((config . "[users.new-bot]")))))
      (save-window-excursion
        (forge-bot--create-user)
        (should (string-match-p "Set host_user" (buffer-string)))
        (kill-buffer)))))

;;; forge-bot-tests.el ends here
