module handshake_bug (
    input  logic        clk_src,
    input  logic        clk_dst,
    input  logic        rst_n,
    input  logic        send,
    input  logic [15:0] data_in,
    output logic [15:0] data_out,
    output logic        valid_out
);
    logic        req_src, ack_s1, ack_s2;
    logic [15:0] data_src;
    logic        req_s1, req_s2, ack_dst;

    always_ff @(posedge clk_src or negedge rst_n) begin
        if (!rst_n) begin
            req_src  <= 1'b0;
            data_src <= 16'd0;
            ack_s1   <= 1'b0;
            ack_s2   <= 1'b0;
        end else begin
            ack_s1 <= ack_dst;
            ack_s2 <= ack_s1;
            // Bug: updates data_src every cycle instead of holding until ack_s2 returns
            data_src <= data_in;
            if (!req_src && !ack_s2 && send) begin
                req_src <= 1'b1;
            end else if (req_src && ack_s2) begin
                req_src <= 1'b0;
            end
        end
    end

    wire cap_en = req_s2 & ~ack_dst;

    always_ff @(posedge clk_dst or negedge rst_n) begin
        if (!rst_n) begin
            req_s1    <= 1'b0;
            req_s2    <= 1'b0;
            ack_dst   <= 1'b0;
            data_out  <= 16'd0;
            valid_out <= 1'b0;
        end else begin
            req_s1    <= req_src;
            req_s2    <= req_s1;
            ack_dst   <= req_s2;
            valid_out <= cap_en;
            if (cap_en) begin
                data_out <= data_src;
            end
        end
    end
endmodule
