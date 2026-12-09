module v_fifo_almost_full (
    input  logic       wclk,
    input  logic       rclk,
    input  logic       rst_n,
    input  logic       winc,
    input  logic [7:0] wdata,
    input  logic       rinc,
    output logic       wfull,
    output logic       walmost_full,
    output logic       rempty,
    output logic       ralmost_empty,
    output logic [7:0] rdata_q
);
    localparam int AW = 3;
    logic [7:0] mem [0:7];
    logic [AW:0] wbin, wgray, rptr_s1, rptr_s2;
    logic [AW:0] rbin, rgray, wptr_s1, wptr_s2;

    wire [AW:0] wbin_n  = wbin + {3'd0, (winc & ~wfull)};
    wire [AW:0] wgray_n = wbin_n ^ (wbin_n >> 1);
    wire [AW:0] rbin_n  = rbin + {3'd0, (rinc & ~rempty)};
    wire [AW:0] rgray_n = rbin_n ^ (rbin_n >> 1);

    function automatic logic [AW:0] g2b(input logic [AW:0] g);
        logic [AW:0] b;
        b[AW] = g[AW];
        for (int i = AW - 1; i >= 0; i--) b[i] = b[i + 1] ^ g[i];
        return b;
    endfunction

    wire [AW:0] rbin_in_w = g2b(rptr_s2);
    wire [AW:0] wbin_in_r = g2b(wptr_s2);
    wire [AW:0] wused = wbin_n - rbin_in_w;
    wire [AW:0] rused = wbin_in_r - rbin_n;

    always_ff @(posedge wclk or negedge rst_n) begin
        if (!rst_n) begin
            wbin <= '0; wgray <= '0; wfull <= 1'b0; walmost_full <= 1'b0;
            rptr_s1 <= '0; rptr_s2 <= '0;
        end else begin
            wbin         <= wbin_n;
            wgray        <= wgray_n;
            wfull        <= (wgray_n == {~rptr_s2[AW:AW-1], rptr_s2[AW-2:0]});
            walmost_full <= (wused >= 4'd6);
            rptr_s1      <= rgray;
            rptr_s2      <= rptr_s1;
        end
    end

    always_ff @(posedge wclk) begin
        if (winc && !wfull) mem[wbin[AW-1:0]] <= wdata;
    end

    always_ff @(posedge rclk or negedge rst_n) begin
        if (!rst_n) begin
            rbin <= '0; rgray <= '0; rempty <= 1'b1; ralmost_empty <= 1'b1;
            wptr_s1 <= '0; wptr_s2 <= '0; rdata_q <= 8'd0;
        end else begin
            rbin          <= rbin_n;
            rgray         <= rgray_n;
            rempty        <= (rgray_n == wptr_s2);
            ralmost_empty <= (rused <= 4'd1);
            wptr_s1       <= wgray;
            wptr_s2       <= wptr_s1;
            if (rinc && !rempty) rdata_q <= mem[rbin[AW-1:0]];
        end
    end
endmodule
