use super::{error, http, Error, Result, WebDav};
use wdeck_remote::{SaveDirectory, SaveTarget};

impl WebDav {
    pub(super) fn mkdir_save(&mut self, dir: &SaveDirectory) -> Result<()> {
        let easy = self.0.request(dir.parts(), true, true)?;
        easy.custom_request("MKCOL").map_err(error)?;
        match http::request(easy, &[], |_, body| Ok(body.is_none()))?.code {
            // 405 may be a concurrent MKCOL. The caller always verifies
            // that this exact name is now a directory before descending.
            201 | 405 => Ok(()),
            code => Err(http::status(code)),
        }
    }

    fn remove_staging(&mut self, path: &[String]) -> Result<()> {
        let easy = self.0.request(path, false, true)?;
        easy.custom_request("DELETE").map_err(error)?;
        match http::request(easy, &[], |_, body| Ok(body.is_none()))?.code {
            200 | 204 => Ok(()),
            code => Err(http::status(code)),
        }
    }

    pub(super) fn write_save(
        &mut self,
        target: &SaveTarget,
        data: &[u8],
        commit: &mut dyn FnMut() -> Result<()>,
    ) -> Result<bool> {
        let destination = self.0.url(target.parts(), false)?;
        let easy = self.0.request(target.temporary(), false, false)?;
        match http::put_temporary(easy, data)?.code {
            201 => (),
            // Never clean a name whose exclusive creation was not confirmed.
            200 | 204 => return Err(Error::Changed),
            code => return Err(http::status(code)),
        }
        let published = (|| {
            let easy = self.0.request(target.temporary(), false, true)?;
            easy.custom_request("MOVE").map_err(error)?;
            let headers = [
                ("Destination", destination.as_str()),
                ("Overwrite", if target.replace() { "T" } else { "F" }),
            ];
            commit()?;
            let response = match http::request(easy, &headers, |_, body| Ok(body.is_none())) {
                // A failed Overwrite: F precondition is not a successful
                // upload. The engine checks the other publisher's bytes.
                Err(Error::Changed) if !target.replace() => return Ok(false),
                result => result?,
            };
            match response.code {
                201 => Ok(true),
                204 if target.replace() => Ok(true),
                204 => Err(Error::Changed),
                code => Err(http::status(code)),
            }
        })();
        if published != Ok(true) {
            self.remove_staging(target.temporary())?;
        } else if target.is_probe() {
            let verified = target.verify_probe(self, data);
            self.remove_staging(target.parts())?;
            verified?;
        }
        published
    }
}
